//! Fan-out of stored deliveries into per-channel messages.
//!
//! ```text
//!   deliveries (state = queued, next_attempt_at <= now)
//!        │ claim_due: lease rows, bump attempts
//!        ▼
//!   current NIP-AR subscription rules for the posting agent
//!        │ per rule:         filter? ── false → nothing
//!        │                           ── true  → the integration's message,
//!        │                                      rendered once per delivery
//!        │                           ── error → failed message (visible)
//!        ▼
//!   complete_fanout: messages + delivery → accepted, in one transaction,
//!   after checking that the relay snapshot is still current
//! ```
//!
//! Caller-selected deliveries evaluate `channel_expr` once to create one message
//! in the destination channel, independently of subscriptions.
//!
//! CEL runs on a blocking thread: each expression is parsed and evaluated on a
//! scoped thread with a large stack, and that must not stall the runtime.
use crate::channel_subscriptions::{ChannelSubscriptions, RuleSet, SubscriptionSource};
use crate::filter::{
    compile_mentions_expr, compile_message_data_expr, compile_message_expr,
    compile_thread_key_expr, Budget, CompileError, Delivery, EvalError,
};
use crate::mentions::{classify, Entries};
use crate::metrics::{
    record_fanout, record_fanout_failure, record_mentions, record_queue_age, FanoutResult,
    MentionOutcome, QueueStage,
};
use crate::signer::SignerError;
use crate::store::{
    storable, ClaimedDelivery, DeliveryMode, FanoutCommit, FanoutOutcome, MessageGroup, NewMessage,
    Store, StoreError,
};
use crate::worker::{budget_spent, poll_forever, CLAIM_LEASE};
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::task::JoinSet;

/// The limits on each expression. Rendered text is capped at the 256 KiB of
/// content the relay accepts in one event, and message data at the same size.
pub const BUDGET: Budget = Budget {
    max_iterations: 10_000,
    timeout: std::time::Duration::from_millis(100),
    max_output_bytes: 256 * 1024,
};

/// What evaluating one delivery against its subscriptions produced.
#[derive(Debug, PartialEq, Eq)]
pub enum Evaluation {
    Settled(FanoutOutcome),
    /// The evaluator itself was unavailable; the lease returns the delivery.
    Retry(String),
}

/// The message sent when the integration has no message expression.
pub fn default_message(delivery: &ClaimedDelivery) -> String {
    format!("{}: {}", delivery.provider.as_str(), delivery.event_type)
}

/// The message an integration renders for one delivery.
struct Rendered {
    content: Arc<str>,
    group_key: Option<String>,
    /// The key of the message group this message replies under.
    thread_key: Option<String>,
    data: Option<Arc<str>>,
    mentions: Entries,
}

/// A delivery's evaluation and the mention entries it rendered.
struct Evaluated {
    evaluation: Evaluation,
    entries: Option<Entries>,
}

/// Evaluate one delivery against the channels' `rules`, or resolve the
/// destination its integration selects when there are none.
fn evaluate(
    delivery: &ClaimedDelivery,
    rules: Option<&RuleSet>,
    channel_override: Option<uuid::Uuid>,
) -> Evaluated {
    let settled = |outcome| Evaluated {
        evaluation: Evaluation::Settled(outcome),
        entries: None,
    };
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&delivery.body) else {
        return settled(FanoutOutcome::Failed(
            "stored payload is not JSON".to_owned(),
        ));
    };
    let input = Delivery::new(delivery.provider.as_str(), &delivery.event_type, &payload);
    let outcome = match rules {
        Some(rules) => fanned(delivery, &input, rules),
        None => directed(delivery, &input, channel_override),
    };
    match outcome {
        Ok((outcome, entries)) => Evaluated {
            evaluation: Evaluation::Settled(outcome),
            entries,
        },
        Err(EvalError::Unavailable(error)) => Evaluated {
            evaluation: Evaluation::Retry(error),
            entries: None,
        },
        Err(error) => settled(FanoutOutcome::Failed(storable(&error.to_string()))),
    }
}

/// One message per rule whose filter matches, all sharing the message rendered
/// once for this delivery. A rule that errors gets a failed message; only an
/// unavailable evaluator fails the whole evaluation.
fn fanned(
    delivery: &ClaimedDelivery,
    input: &Delivery,
    rules: &RuleSet,
) -> Result<(FanoutOutcome, Option<Entries>), EvalError> {
    let mut rendered = None;
    let mut messages = Vec::new();
    for rule in rules.rules() {
        let result = match rule.filter.matches(input, &BUDGET) {
            Ok(false) => continue,
            Ok(true) => rendered
                .get_or_insert_with(|| message_for(delivery, input))
                .as_ref()
                .map_err(Clone::clone),
            Err(error) => Err(error),
        };
        let (content, group, thread_group, data, mentions) = match result {
            Ok(message) => {
                let (group, thread_group) = placement(delivery, rule.channel, message);
                (
                    Ok(Arc::clone(&message.content)),
                    group,
                    thread_group,
                    message.data.clone(),
                    message.mentions.keys.clone(),
                )
            }
            Err(error @ EvalError::Unavailable(_)) => return Err(error),
            Err(error) => (Err(storable(&error.to_string())), None, None, None, vec![]),
        };
        messages.push(NewMessage {
            group,
            thread_group,
            subscription_id: rule.id,
            channel_id: rule.channel,
            content,
            data,
            mentions,
        });
    }
    let entries = rendered.and_then(|r: Result<Rendered, EvalError>| r.ok().map(|m| m.mentions));
    Ok((FanoutOutcome::Fanned { messages }, entries))
}

/// The one message for the channel that `channel_expr` selects.
fn directed(
    delivery: &ClaimedDelivery,
    input: &Delivery,
    channel_override: Option<uuid::Uuid>,
) -> Result<(FanoutOutcome, Option<Entries>), EvalError> {
    let failed = |error: &str| EvalError::Failed(error.to_owned());
    let author = delivery
        .source_agent
        .ok_or_else(|| failed("caller-selected routing requires a registered source-agent"))?;
    let source = delivery
        .config
        .expressions
        .channel_expr
        .as_deref()
        .ok_or_else(|| failed("missing channel_expr"))?;
    let channel = match channel_override {
        Some(id) => Some(id),
        None => uuid::Uuid::parse_str(&render(source, input)?).ok(),
    }
    .filter(|id| !id.is_nil())
    .ok_or_else(|| failed("channel_expr must return a non-nil channel UUID"))?;
    let message = message_for(delivery, input)?;
    let (group, thread_group) = placement(delivery, channel, &message);
    let outcome = FanoutOutcome::Directed {
        author,
        message: NewMessage {
            // One direct outbox row per delivery. The store records its routing origin separately.
            subscription_id: channel,
            channel_id: channel,
            group,
            thread_group,
            content: Ok(message.content),
            data: message.data,
            mentions: message.mentions.keys.clone(),
        },
    };
    Ok((outcome, Some(message.mentions)))
}

/// The group a message joins, or the group it replies under.
fn placement(
    delivery: &ClaimedDelivery,
    channel: uuid::Uuid,
    message: &Rendered,
) -> (Option<MessageGroup>, Option<String>) {
    match message.thread_key.as_deref() {
        Some(key) => (
            None,
            message_group(delivery, channel, Some(key)).map(|g| g.id),
        ),
        None => (
            message_group(delivery, channel, message.group_key.as_deref()),
            None,
        ),
    }
}

fn message_group(
    delivery: &ClaimedDelivery,
    channel: uuid::Uuid,
    key: Option<&str>,
) -> Option<MessageGroup> {
    let key = key?;
    let mut hash = Sha256::new();
    hash.update(delivery.integration_id.as_bytes());
    hash.update(channel.as_bytes());
    hash.update(key.as_bytes());
    Some(MessageGroup {
        id: hex::encode(hash.finalize()),
        action: delivery.config.group_key_action,
    })
}

fn render(source: &str, input: &Delivery) -> Result<String, EvalError> {
    compile_message_expr(source)
        .map_err(compile_failure)?
        .render(input, &BUDGET)
}

/// An expression that compiled when it was written can still fail to compile
/// now; only a parser that could not start is worth a retry.
fn compile_failure(error: CompileError) -> EvalError {
    match error {
        CompileError::Unavailable(error) => EvalError::Unavailable(error),
        error => EvalError::Failed(error.to_string()),
    }
}

/// Render the integration's message for this delivery.
fn message_for(delivery: &ClaimedDelivery, input: &Delivery) -> Result<Rendered, EvalError> {
    let config = &delivery.config;
    let content = match config.expressions.message_expr.as_deref() {
        Some(source) => render(source, input)?,
        None => default_message(delivery),
    };
    if content.contains('\0') {
        return Err(EvalError::Failed("message contains a NUL character".into()));
    }
    let thread_key = config
        .expressions
        .thread_key_expr
        .as_deref()
        .map(|source| {
            compile_thread_key_expr(source)
                .map_err(compile_failure)?
                .render(input, &BUDGET)
        })
        .transpose()?
        .flatten()
        .filter(|key| !key.is_empty());
    let group_key = match thread_key {
        Some(_) => None,
        None => config
            .expressions
            .group_key_expr
            .as_deref()
            .map(|source| render(source, input))
            .transpose()?,
    };
    if group_key.as_deref() == Some("") {
        return Err(EvalError::Failed(
            "group_key_expr returned an empty key".into(),
        ));
    }
    let data = config
        .expressions
        .message_data_expr
        .as_deref()
        .map(|source| {
            compile_message_data_expr(source)
                .map_err(compile_failure)?
                .render(input, &BUDGET)
        })
        .transpose()?;
    let mut mentions = match config.expressions.mentions_expr.as_deref() {
        Some(source) => {
            let (values, skipped) = compile_mentions_expr(source)
                .map_err(compile_failure)?
                .render(input, &BUDGET)?;
            let mut entries = classify(&values);
            entries.invalid += skipped;
            entries
        }
        None => Entries::default(),
    };
    mentions.keys.truncate(buzz_sdk::mentions::MENTION_CAP);
    Ok(Rendered {
        content: content.into(),
        group_key,
        thread_key,
        data: data.map(Arc::from),
        mentions,
    })
}

/// Drains queued deliveries into the message outbox.
pub struct Fanout {
    pub(crate) store: Arc<dyn Store>,
    /// The channels' current subscription rules.
    pub(crate) subscriptions: Arc<dyn SubscriptionSource>,
    pub(crate) channel_names: Option<Arc<crate::channel_names::ChannelNames>>,
    /// Deliveries claimed and evaluated per poll.
    pub(crate) concurrency: usize,
    /// How long after receipt a delivery keeps retrying before it fails.
    pub(crate) retry_max_age: Duration,
    /// Injectable clock.
    pub(crate) now: fn() -> DateTime<Utc>,
}

impl Fanout {
    /// Fan out the deliveries in `store` to the channels subscribed through
    /// `subscriptions`, `concurrency` at a time.
    pub fn new(
        store: Arc<dyn Store>,
        subscriptions: Arc<ChannelSubscriptions>,
        concurrency: usize,
        retry_max_age: Duration,
    ) -> Self {
        Self {
            store,
            subscriptions,
            channel_names: None,
            concurrency,
            retry_max_age,
            now: Utc::now,
        }
    }

    /// Enable the local channel-name pilot.
    pub fn with_channel_names(mut self, names: Arc<crate::channel_names::ChannelNames>) -> Self {
        self.channel_names = Some(names);
        self
    }

    /// Claim one batch and fan it out. Returns how many deliveries were claimed.
    pub(crate) async fn run_once(&self) -> Result<usize, StoreError> {
        let now = (self.now)();
        let batch = self
            .store
            .claim_due(now, CLAIM_LEASE, self.concurrency.max(1))
            .await?;
        let claimed = batch.len();
        let mut tasks = JoinSet::new();
        for delivery in batch {
            let store = Arc::clone(&self.store);
            let subscriptions = Arc::clone(&self.subscriptions);
            let channel_names = self.channel_names.clone();
            let retry_max_age = self.retry_max_age;
            let now_fn = self.now;
            tasks.spawn(async move {
                let fanned = fan_out(
                    &*store,
                    delivery,
                    retry_max_age,
                    now_fn,
                    &*subscriptions,
                    channel_names.as_deref(),
                );
                if let Err(error) = fanned.await {
                    record_fanout_failure();
                    tracing::warn!(%error, "webhook gateway fan-out could not reach the store");
                }
            });
        }
        while tasks.join_next().await.is_some() {}
        Ok(claimed)
    }

    /// Poll the store until the task is aborted.
    pub async fn run(self) {
        let failed = |error| {
            record_fanout_failure();
            tracing::warn!(%error, "webhook gateway fan-out poll failed");
        };
        poll_forever(|| self.run_once(), failed).await
    }
}

async fn fan_out(
    store: &dyn Store,
    delivery: ClaimedDelivery,
    retry_max_age: Duration,
    now: fn() -> DateTime<Utc>,
    subscriptions: &dyn SubscriptionSource,
    channel_names: Option<&crate::channel_names::ChannelNames>,
) -> Result<(), StoreError> {
    let (integration_id, delivery_id, received_at, attempts) = (
        delivery.integration_id,
        delivery.delivery_id.clone(),
        delivery.received_at,
        delivery.attempts,
    );
    let (evaluation, entries) = evaluate_delivery(delivery, subscriptions, channel_names).await;
    let outcome = match evaluation {
        Evaluation::Settled(outcome) => outcome,
        Evaluation::Retry(error) if budget_spent(received_at, retry_max_age, now()) => {
            FanoutOutcome::Failed(format!("retry budget exhausted: {error}"))
        }
        Evaluation::Retry(error) => {
            // Leave the row leased; it returns when the lease ends.
            record_fanout(FanoutResult::Retry);
            record_queue_age(
                QueueStage::Fanout,
                FanoutResult::Retry.label(),
                received_at,
                now(),
            );
            tracing::warn!(%error, "webhook gateway fan-out deferred");
            return Ok(());
        }
    };
    let result = match &outcome {
        FanoutOutcome::Fanned { messages } => {
            FanoutResult::Fanned(u64::try_from(messages.len()).unwrap_or(u64::MAX))
        }
        FanoutOutcome::Directed { .. } => FanoutResult::Fanned(1),
        FanoutOutcome::Failed(_) => FanoutResult::Failed,
    };
    let queued = queued_messages(&outcome);
    let settled_at = now();
    match store
        .complete_fanout(integration_id, &delivery_id, attempts, outcome, settled_at)
        .await?
    {
        FanoutCommit::Settled => {
            record_fanout(result);
            record_queue_age(QueueStage::Fanout, result.label(), received_at, settled_at);
            if let Some(entries) = &entries {
                record_mention_entries(queued, entries);
            }
        }
        FanoutCommit::Lost => {}
    }
    Ok(())
}

/// Evaluate on a blocking thread, against the channels' current rules when
/// the delivery fans out to subscriptions. Rules that changed meanwhile make
/// the evaluation a retry.
async fn evaluate_delivery(
    delivery: ClaimedDelivery,
    subscriptions: &dyn SubscriptionSource,
    channel_names: Option<&crate::channel_names::ChannelNames>,
) -> (Evaluation, Option<Entries>) {
    let mut channel_override = None;
    if let Some(names) = channel_names {
        match fallback_name(&delivery, names.integration) {
            Ok(Some(name)) => match tokio::time::timeout(
                std::time::Duration::from_secs(8),
                names.resolve(&delivery, &name),
            )
            .await
            .unwrap_or_else(|_| Err(SignerError::Unavailable("channel lookup timed out".into())))
            {
                Ok(id) => channel_override = Some(id),
                Err(SignerError::Unavailable(error)) => return (Evaluation::Retry(error), None),
                Err(SignerError::Unconfigured(error)) => {
                    return (Evaluation::Settled(FanoutOutcome::Failed(error)), None)
                }
            },
            Ok(None) => {}
            Err(error) => return (Evaluation::Settled(FanoutOutcome::Failed(error)), None),
        }
    }
    let snapshot = match delivery.config.delivery_mode {
        DeliveryMode::CallerSelectsChannel => None,
        DeliveryMode::ChannelSubscriptions => match subscriptions
            .snapshot(
                &delivery.community_host,
                delivery.integration_id,
                delivery.source_agent,
            )
            .await
        {
            Ok(snapshot) => Some(snapshot),
            Err(SignerError::Unavailable(error)) => return (Evaluation::Retry(error), None),
            Err(SignerError::Unconfigured(error)) => {
                return (Evaluation::Settled(FanoutOutcome::Failed(error)), None)
            }
        },
    };
    let rules = snapshot
        .as_ref()
        .map(|snapshot| Arc::clone(&snapshot.rules));
    let evaluated = tokio::task::spawn_blocking(move || {
        evaluate(&delivery, rules.as_deref(), channel_override)
    })
    .await;
    if snapshot.is_some_and(|snapshot| !snapshot.is_current()) {
        return (
            Evaluation::Retry("channel subscriptions changed during fan-out".into()),
            None,
        );
    }
    let Ok(Evaluated {
        evaluation,
        entries,
    }) = evaluated
    else {
        return (Evaluation::Retry("evaluator task failed".into()), None);
    };
    (evaluation, entries)
}

fn queued_messages(outcome: &FanoutOutcome) -> usize {
    match outcome {
        FanoutOutcome::Fanned { messages } => messages
            .iter()
            .filter(|message| message.content.is_ok())
            .count(),
        FanoutOutcome::Directed { .. } => 1,
        FanoutOutcome::Failed(_) => 0,
    }
}

fn record_mention_entries(queued: usize, entries: &Entries) {
    if queued == 0 {
        return;
    }
    record_mentions(MentionOutcome::Invalid, entries.invalid);
    record_mentions(MentionOutcome::Tagged, entries.keys.len() * queued);
}

fn fallback_name(
    delivery: &ClaimedDelivery,
    integration: uuid::Uuid,
) -> Result<Option<String>, String> {
    if delivery.provider != crate::store::Provider::Internal
        || integration != delivery.integration_id
        || delivery.config.delivery_mode != DeliveryMode::CallerSelectsChannel
        || delivery.config.expressions.channel_expr.as_deref() != Some("payload.channel_id")
    {
        return Ok(None);
    }
    let Ok(serde_json::Value::Object(payload)) = serde_json::from_slice(&delivery.body) else {
        return Ok(None);
    };
    if payload.contains_key("channel_id") {
        return Ok(None);
    }
    payload
        .get("channel_name")
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "channel_name must be a string".to_owned())
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel_subscriptions::fixtures::TestSubscriptions;
    use crate::store::{
        seed_test_secret, DeliveryState, IntegrationConfig, IntegrationExpressions, MemoryStore,
        MessageKey, Mutation, NewDelivery, Operation, OutboxStore, Provider,
    };
    use chrono::TimeZone;
    use uuid::Uuid;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2024, 5, 1, 12, 0, 0).unwrap()
    }

    fn one_second_later() -> DateTime<Utc> {
        t0() + Duration::seconds(1)
    }

    async fn integration(
        store: &MemoryStore,
        message_expr: Option<&str>,
        message_data_expr: Option<&str>,
    ) -> Uuid {
        let integration_id = Uuid::new_v4();
        let operation = Operation {
            operation_id: Uuid::new_v4(),
            integration_id,
            revision: 1,
            mutation: Mutation::CreateIntegration {
                registration: None,
                community_host: "acme.communities.example.org".to_owned(),
                provider: Provider::Github,
                config: IntegrationConfig {
                    expressions: IntegrationExpressions {
                        message_expr: message_expr.map(str::to_owned),
                        message_data_expr: message_data_expr.map(str::to_owned),
                        ..Default::default()
                    },
                    ..IntegrationConfig::default()
                },
            },
        };
        store.apply(operation, t0()).await.unwrap();
        integration_id
    }

    async fn deliver(store: &MemoryStore, integration_id: Uuid, id: &str, body: &[u8]) {
        let secret_id = seed_test_secret(store, integration_id, t0()).await;
        store
            .insert_delivery(NewDelivery {
                integration_id,
                secret_id,
                delivery_id: id.to_owned(),
                event_type: "pull_request.opened".to_owned(),
                body: body.to_vec(),
                received_at: t0(),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn mentions_become_stored_pubkeys_and_invalid_entries_never_fail_the_delivery() {
        let direct = nostr::Keys::generate().public_key();
        let body = format!(r#"{{"who":"{}"}}"#, direct.to_hex());
        let store = Arc::new(MemoryStore::default());
        let integration_id = Uuid::new_v4();
        let operation = Operation {
            operation_id: Uuid::new_v4(),
            integration_id,
            revision: 1,
            mutation: Mutation::CreateIntegration {
                registration: None,
                community_host: "acme.communities.example.org".to_owned(),
                provider: Provider::Github,
                config: IntegrationConfig {
                    expressions: IntegrationExpressions {
                        mentions_expr: Some(r#"["@alice", payload.who, "??"]"#.into()),
                        ..Default::default()
                    },
                    ..IntegrationConfig::default()
                },
            },
        };
        store.apply(operation, t0()).await.unwrap();
        deliver(&store, integration_id, "d-1", body.as_bytes()).await;
        let agent = nostr::Keys::generate().public_key();
        let mut subscriptions = TestSubscriptions::default();
        let rule = subscriptions
            .add(integration_id, agent, Uuid::new_v4(), "true")
            .await;
        let fanout = Fanout {
            store: store.clone(),
            subscriptions: Arc::new(subscriptions),
            channel_names: None,
            concurrency: 1,
            retry_max_age: Duration::hours(24),
            now: one_second_later,
        };
        assert_eq!(fanout.run_once().await.unwrap(), 1);
        let key = MessageKey {
            integration_id,
            delivery_id: "d-1".into(),
            subscription_id: rule,
        };
        assert_eq!(store.message(&key).map(|m| m.mentions), Some(vec![direct]));
        assert_eq!(
            store.delivery(integration_id, "d-1").unwrap().state,
            DeliveryState::Accepted
        );
    }

    #[tokio::test]
    async fn mentions_beyond_the_cap_are_dropped_in_order() {
        let keys: Vec<nostr::PublicKey> = (0..buzz_sdk::mentions::MENTION_CAP + 5)
            .map(|_| nostr::Keys::generate().public_key())
            .collect();
        let hex: Vec<String> = keys.iter().map(|k| k.to_hex()).collect();
        let store = Arc::new(MemoryStore::default());
        let integration_id = Uuid::new_v4();
        let operation = Operation {
            operation_id: Uuid::new_v4(),
            integration_id,
            revision: 1,
            mutation: Mutation::CreateIntegration {
                registration: None,
                community_host: "acme.communities.example.org".to_owned(),
                provider: Provider::Github,
                config: IntegrationConfig {
                    expressions: IntegrationExpressions {
                        mentions_expr: Some("payload.who".into()),
                        ..Default::default()
                    },
                    ..IntegrationConfig::default()
                },
            },
        };
        store.apply(operation, t0()).await.unwrap();
        let body = serde_json::to_vec(&serde_json::json!({ "who": hex })).unwrap();
        deliver(&store, integration_id, "d-1", &body).await;
        let mut subscriptions = TestSubscriptions::default();
        let rule = subscriptions
            .add(
                integration_id,
                nostr::Keys::generate().public_key(),
                Uuid::new_v4(),
                "true",
            )
            .await;
        let fanout = Fanout {
            store: store.clone(),
            subscriptions: Arc::new(subscriptions),
            channel_names: None,
            concurrency: 1,
            retry_max_age: Duration::hours(24),
            now: one_second_later,
        };
        assert_eq!(fanout.run_once().await.unwrap(), 1);
        let key = MessageKey {
            integration_id,
            delivery_id: "d-1".into(),
            subscription_id: rule,
        };
        let stored = store.message(&key).unwrap().mentions;
        assert_eq!(stored, keys[..buzz_sdk::mentions::MENTION_CAP]);
    }

    #[tokio::test]
    async fn name_fallback_requires_pilot_and_absent_id() {
        let store = MemoryStore::default();
        let id = integration(&store, None, None).await;
        deliver(&store, id, "fallback", br##"{"channel_name":"#Ops"}"##).await;
        let mut delivery = store
            .claim_due(t0(), CLAIM_LEASE, 1)
            .await
            .unwrap()
            .remove(0);
        delivery.provider = Provider::Internal;
        delivery.config.delivery_mode = DeliveryMode::CallerSelectsChannel;
        delivery.config.expressions.channel_expr = Some("payload.channel_id".into());
        assert_eq!(fallback_name(&delivery, id), Ok(Some("#Ops".into())));
        assert_eq!(fallback_name(&delivery, Uuid::new_v4()), Ok(None));
        delivery.body = br#"{"channel_id":"bad","channel_name":"ops"}"#.to_vec();
        assert_eq!(fallback_name(&delivery, id), Ok(None));
        delivery.body = br#"{"channel_id":null,"channel_name":"ops"}"#.to_vec();
        assert_eq!(fallback_name(&delivery, id), Ok(None));
        delivery.body = br#"{"channel_name":"ops"}"#.to_vec();
        delivery.provider = Provider::Github;
        assert_eq!(fallback_name(&delivery, id), Ok(None));
        delivery.provider = Provider::Internal;
        delivery.config.expressions.channel_expr = Some("payload.other".into());
        assert_eq!(fallback_name(&delivery, id), Ok(None));
        delivery.config.expressions.channel_expr = Some("payload.channel_id".into());
        delivery.body = br#"{"channel_name":123}"#.to_vec();
        assert!(fallback_name(&delivery, id).is_err());
    }

    #[tokio::test]
    async fn a_resolved_channel_name_scopes_the_thread_and_keeps_mentions() {
        let store = MemoryStore::default();
        let id = integration(&store, Some("payload.message"), None).await;
        let who = nostr::Keys::generate().public_key();
        let body = serde_json::json!({
            "channel_name": "ops", "message": "Paged", "who": who.to_hex(), "parent": "incident-1"
        });
        deliver(&store, id, "named", &serde_json::to_vec(&body).unwrap()).await;
        let mut delivery = store
            .claim_due(t0(), CLAIM_LEASE, 1)
            .await
            .unwrap()
            .remove(0);
        delivery.source_agent = Some(nostr::Keys::generate().public_key());
        delivery.config.delivery_mode = DeliveryMode::CallerSelectsChannel;
        let expressions = &mut delivery.config.expressions;
        expressions.channel_expr = Some("payload.channel_id".into());
        expressions.mentions_expr = Some("[payload.who]".into());
        expressions.thread_key_expr = Some("payload.parent".into());

        let resolved = Uuid::new_v4();
        let Evaluation::Settled(FanoutOutcome::Directed { message, .. }) =
            evaluate(&delivery, None, Some(resolved)).evaluation
        else {
            panic!("expected a directed delivery");
        };
        assert_eq!(message.channel_id, resolved);
        assert_eq!(message.mentions, vec![who]);
        assert_eq!(message.group, None);
        assert_eq!(
            message.thread_group,
            message_group(&delivery, resolved, Some("incident-1")).map(|group| group.id)
        );
    }

    #[test]
    fn only_a_parser_that_could_not_start_is_retried() {
        assert!(matches!(
            compile_failure(CompileError::Unavailable("no threads".to_owned())),
            EvalError::Unavailable(_)
        ));
        assert!(matches!(
            compile_failure(CompileError::Empty),
            EvalError::Failed(_)
        ));
    }

    #[test]
    fn rendered_text_and_data_are_capped_at_the_relay_content_limit() {
        const LIMIT: usize = 256 * 1024;
        let input = |bytes: usize| {
            Delivery::new(
                "github",
                "push",
                &serde_json::json!({"text": "x".repeat(bytes)}),
            )
        };
        assert_eq!(
            render("payload.text", &input(LIMIT)).map(|text| text.len()),
            Ok(LIMIT)
        );
        assert_eq!(
            render("payload.text", &input(LIMIT + 1)),
            Err(EvalError::TooLarge(LIMIT))
        );
        // Serialized as a JSON string, the data is two quotes longer than the text.
        let data = |bytes: usize| {
            compile_message_data_expr("payload.text")
                .unwrap()
                .render(&input(bytes), &BUDGET)
        };
        assert_eq!(data(LIMIT - 2).map(|json| json.len()), Ok(LIMIT));
        assert_eq!(data(LIMIT - 1), Err(EvalError::TooLarge(LIMIT)));
    }

    #[tokio::test]
    async fn matching_channels_share_rendered_allocations_and_keep_their_destinations() {
        let store = MemoryStore::default();
        let id = integration(&store, Some("payload.title"), Some("payload")).await;
        deliver(&store, id, "d-1", br#"{"title":"Example"}"#).await;
        let mut delivery = store
            .claim_due(t0(), CLAIM_LEASE, 1)
            .await
            .unwrap()
            .remove(0);
        delivery.config.expressions.group_key_expr = Some("payload.title".into());
        let attempts = delivery.attempts;
        let agent = nostr::Keys::generate().public_key();
        let mut subscriptions = TestSubscriptions::default();
        let channels = [Uuid::new_v4(), Uuid::new_v4()];
        let mut destinations = Vec::new();
        for channel in channels {
            let subscription = subscriptions.add(id, agent, channel, "true").await;
            destinations.push((subscription, channel));
        }

        let Evaluation::Settled(FanoutOutcome::Fanned { messages }) =
            evaluate_delivery(delivery, &subscriptions, None).await.0
        else {
            panic!("expected a fanned delivery");
        };
        let [first, second] = messages.as_slice() else {
            panic!("expected two matching subscriptions");
        };
        assert!(Arc::ptr_eq(
            first.content.as_ref().unwrap(),
            second.content.as_ref().unwrap()
        ));
        assert!(Arc::ptr_eq(
            first.data.as_ref().unwrap(),
            second.data.as_ref().unwrap()
        ));
        assert_ne!(
            first.group.as_ref().unwrap().id,
            second.group.as_ref().unwrap().id
        );
        store
            .complete_fanout(
                id,
                "d-1",
                attempts,
                FanoutOutcome::Fanned { messages },
                t0(),
            )
            .await
            .unwrap();
        for (subscription_id, channel_id) in destinations {
            let key = MessageKey {
                integration_id: id,
                delivery_id: "d-1".into(),
                subscription_id,
            };
            assert_eq!(store.message(&key).unwrap().channel_id, channel_id);
        }
    }

    /// A subscription source whose relay session is not ready yet.
    struct NotReady;

    #[async_trait::async_trait]
    impl SubscriptionSource for NotReady {
        async fn snapshot(
            &self,
            _: &str,
            _: Uuid,
            _: Option<nostr::PublicKey>,
        ) -> Result<crate::channel_subscriptions::Snapshot, SignerError> {
            Err(SignerError::Unavailable("not ready".into()))
        }
    }

    fn queue_age(scrape: &str, outcome: &str, series: &str) -> Option<f64> {
        let name = format!(
            r#"webhook_gateway_queue_age_seconds_{series}{{stage="fanout",outcome="{outcome}"}} "#
        );
        scrape
            .lines()
            .find_map(|line| line.strip_prefix(name.as_str()))
            .and_then(|value| value.parse().ok())
    }

    #[tokio::test]
    async fn each_retry_and_settlement_records_how_long_the_delivery_waited() {
        fn five_seconds_later() -> DateTime<Utc> {
            t0() + Duration::seconds(5)
        }
        fn after_the_lease() -> DateTime<Utc> {
            t0() + Duration::seconds(80)
        }
        let store = Arc::new(MemoryStore::default());
        let id = integration(&store, None, None).await;
        let mut subscriptions = TestSubscriptions::default();
        subscriptions
            .add(
                id,
                nostr::Keys::generate().public_key(),
                Uuid::new_v4(),
                "true",
            )
            .await;
        deliver(&store, id, "d-1", br#"{"action":"opened"}"#).await;
        let (recorder, handle) = crate::metrics::test_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let deferred = Fanout {
            store: store.clone(),
            subscriptions: Arc::new(NotReady),
            channel_names: None,
            concurrency: 1,
            retry_max_age: Duration::hours(24),
            now: five_seconds_later,
        };
        assert_eq!(deferred.run_once().await.unwrap(), 1);
        let settled = Fanout {
            subscriptions: Arc::new(subscriptions),
            channel_names: None,
            now: after_the_lease,
            ..deferred
        };
        assert_eq!(settled.run_once().await.unwrap(), 1);

        // The webhook arrived at t0: the retry came 5 s later, the fan-out 80 s.
        let scrape = handle.render();
        for (outcome, seconds) in [("retry", 5.0), ("fanned", 80.0)] {
            assert_eq!(
                queue_age(&scrape, outcome, "sum"),
                Some(seconds),
                "{scrape}"
            );
            assert_eq!(queue_age(&scrape, outcome, "count"), Some(1.0), "{scrape}");
        }
    }

    #[tokio::test]
    async fn deliveries_fan_out_to_matching_subscriptions_with_the_integration_message() {
        let store = Arc::new(MemoryStore::default());
        let opened = r#"payload.action == "opened""#;
        let agent = nostr::Keys::generate().public_key();
        let mut subscriptions = TestSubscriptions::default();
        let plain = integration(&store, None, None).await;
        let everything = subscriptions
            .add(plain, agent, Uuid::new_v4(), "true")
            .await;
        let closed = subscriptions
            .add(
                plain,
                agent,
                Uuid::new_v4(),
                r#"payload.action == "closed""#,
            )
            .await;
        let broken = subscriptions
            .add(plain, agent, Uuid::new_v4(), "payload.missing == 1")
            .await;
        let templated = integration(
            &store,
            Some(r#""PR #" + string(payload.number) + ": " + payload.title"#),
            Some(r#"{"number": payload.number, "title": payload.title}"#),
        )
        .await;
        let shared = [
            subscriptions
                .add(templated, agent, Uuid::new_v4(), "true")
                .await,
            subscriptions
                .add(templated, agent, Uuid::new_v4(), opened)
                .await,
        ];
        let unstorable = integration(&store, Some(r#""x" + payload.nul"#), None).await;
        let nul = subscriptions
            .add(unstorable, agent, Uuid::new_v4(), opened)
            .await;
        let unrenderable = integration(&store, None, Some("payload.missing")).await;
        let no_data = subscriptions
            .add(unrenderable, agent, Uuid::new_v4(), opened)
            .await;
        let body = br#"{"action":"opened","number":7,"title":"Fix it","nul":"\u0000"}"#;
        for integration_id in [plain, templated, unstorable, unrenderable] {
            deliver(&store, integration_id, "d-1", body).await;
        }
        deliver(&store, plain, "d-2", b"not json").await;

        let fanout = Fanout {
            store: store.clone(),
            subscriptions: Arc::new(subscriptions),
            channel_names: None,
            concurrency: 8,
            retry_max_age: Duration::hours(24),
            now: one_second_later,
        };
        assert_eq!(fanout.run_once().await.unwrap(), 5);
        assert_eq!(fanout.run_once().await.unwrap(), 0, "settled exactly once");

        let delivery = store.delivery(plain, "d-1").unwrap();
        assert_eq!(delivery.state, DeliveryState::Accepted);
        assert!(delivery.delivery.body.is_empty());
        let message = |integration_id, subscription_id| {
            store.message(&MessageKey {
                integration_id,
                delivery_id: "d-1".to_owned(),
                subscription_id,
            })
        };
        let default = message(plain, everything).unwrap();
        assert_eq!(default.content, "github: pull_request.opened");
        assert_eq!(default.state, DeliveryState::Queued);
        assert_eq!(default.data, None);
        assert_eq!(default.received_at, t0());
        assert!(message(plain, closed).is_none());
        let failed = message(plain, broken).unwrap();
        assert_eq!(failed.state, DeliveryState::Failed);
        assert!(failed.last_error.unwrap().contains("missing"));
        for subscription_id in shared {
            let rendered = message(templated, subscription_id).unwrap();
            assert_eq!(rendered.content, "PR #7: Fix it");
            assert_eq!(
                rendered.data.as_deref(),
                Some(r#"{"number":7,"title":"Fix it"}"#)
            );
            assert_eq!(rendered.state, DeliveryState::Queued);
        }
        let refused = message(unstorable, nul).unwrap();
        assert_eq!(refused.state, DeliveryState::Failed);
        assert_eq!(
            refused.last_error.as_deref(),
            Some("message contains a NUL character")
        );

        let failed = message(unrenderable, no_data).unwrap();
        assert_eq!(failed.state, DeliveryState::Failed);
        assert_eq!(failed.data, None);

        let bad = store.delivery(plain, "d-2").unwrap();
        assert_eq!(bad.state, DeliveryState::Failed);
        assert_eq!(
            bad.last_error.as_deref(),
            Some("stored payload is not JSON")
        );
    }
}
