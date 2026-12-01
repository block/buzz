//! Fan-out of stored deliveries into per-channel messages.
//!
//! ```text
//!   deliveries (state = queued, next_attempt_at <= now)
//!        │ claim_due: lease rows, bump attempts
//!        ▼
//!   live subscriptions of the integration
//!        │ per subscription: filter? ── false → nothing
//!        │                           ── true  → the integration's message,
//!        │                                      rendered once per delivery
//!        │                           ── error → failed message (visible)
//!        ▼
//!   complete_fanout: messages + delivery → accepted, in one transaction,
//!   only if those are still the live subscriptions (else due again now)
//! ```
//!
//! Caller-selected deliveries evaluate `channel_expr` once to create one message
//! in the destination channel, independently of subscriptions.
//!
//! CEL runs on a blocking thread: each expression is parsed and evaluated on a
//! scoped thread with a large stack, and that must not stall the runtime.
use crate::channel_subscriptions::{ChannelSubscriptions, Snapshot};
use crate::filter::{
    compile_filter, compile_message_data_expr, compile_message_expr, Budget, CompileError,
    Delivery, EvalError,
};
use crate::metrics::{record_fanout, record_forwarder_failure, FanoutResult};
use crate::signer::SignerError;
use crate::store::{
    storable, ClaimedDelivery, DeliveryMode, Evaluated, FanoutCommit, FanoutOutcome, NewMessage,
    Store, StoreError, Subscription,
};
use crate::subscription_artifact::Rule;
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::task::JoinSet;
use uuid::Uuid;

const CLAIM_LEASE: Duration = Duration::seconds(60);
const IDLE_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// The limits on each subscription expression. A message is capped at the
/// outbox column's 16 KiB.
pub const BUDGET: Budget = Budget {
    max_iterations: 10_000,
    timeout: std::time::Duration::from_millis(100),
    max_output_bytes: 16 * 1024,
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

/// Resolve the caller-selected destination or evaluate the live subscriptions,
/// rendering the message once for this delivery.
pub fn evaluate(delivery: &ClaimedDelivery, subscriptions: &[Subscription]) -> Evaluation {
    evaluate_routes(
        delivery,
        subscriptions.iter().map(Route::Stored),
        |messages| FanoutOutcome::Fanned {
            messages,
            evaluated: Evaluated::of(subscriptions),
        },
    )
}

enum Route<'a> {
    Stored(&'a Subscription),
    Channel(&'a Rule),
}

impl Route<'_> {
    fn destination(&self) -> (Uuid, Uuid) {
        match self {
            Self::Stored(subscription) => (subscription.id, subscription.channel_id),
            Self::Channel(rule) => (rule.id, rule.channel),
        }
    }

    fn matches(&self, input: &Delivery) -> Result<bool, EvalError> {
        match self {
            Self::Stored(subscription) => filter_matches(input, subscription),
            Self::Channel(rule) => rule.filter.matches(input, &BUDGET),
        }
    }
}

fn evaluate_routes<'a>(
    delivery: &ClaimedDelivery,
    routes: impl Iterator<Item = Route<'a>>,
    finish: impl FnOnce(Vec<NewMessage>) -> FanoutOutcome,
) -> Evaluation {
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&delivery.body) else {
        return Evaluation::Settled(FanoutOutcome::Failed(
            "stored payload is not JSON".to_owned(),
        ));
    };
    let input = Delivery::new(delivery.provider.as_str(), &delivery.event_type, &payload);
    if delivery.config.delivery_mode == DeliveryMode::CallerSelectsChannel {
        let Some(author) = delivery.source_agent else {
            return Evaluation::Settled(FanoutOutcome::Failed(
                "caller-selected routing requires a registered source-agent".into(),
            ));
        };
        return match directed_message(delivery, &input) {
            Ok(message) => Evaluation::Settled(FanoutOutcome::Directed { message, author }),
            Err(EvalError::Unavailable(error)) => Evaluation::Retry(error),
            Err(error) => Evaluation::Settled(FanoutOutcome::Failed(storable(&error.to_string()))),
        };
    }
    let mut rendered = None;
    let mut messages = Vec::new();
    for route in routes {
        let (subscription_id, channel_id) = route.destination();
        let result = match route.matches(&input) {
            Ok(false) => continue,
            Ok(true) => rendered
                .get_or_insert_with(|| message_for(delivery, &input))
                .as_ref()
                .map_err(Clone::clone),
            Err(error) => Err(error),
        };
        let (content, group, data) = match result {
            Ok((text, key, data)) => {
                let group = message_group(delivery, channel_id, key.as_deref());
                (Ok(text.clone()), group, data.clone())
            }
            Err(EvalError::Unavailable(error)) => return Evaluation::Retry(error),
            Err(error) => (Err(storable(&error.to_string())), None, None),
        };
        messages.push(NewMessage {
            group,
            subscription_id,
            channel_id,
            content,
            data,
        });
    }
    Evaluation::Settled(finish(messages))
}

fn directed_message(delivery: &ClaimedDelivery, input: &Delivery) -> Result<NewMessage, EvalError> {
    let source = delivery
        .config
        .channel_expr
        .as_deref()
        .ok_or_else(|| EvalError::Failed("missing channel_expr".into()))?;
    let value = render(source, input)?;
    let channel = uuid::Uuid::parse_str(&value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(|| {
            EvalError::Failed("channel_expr must return a non-nil channel UUID".into())
        })?;
    let (content, key, data) = message_for(delivery, input)?;
    Ok(NewMessage {
        // One direct outbox row per delivery. The store records its routing origin separately.
        subscription_id: channel,
        channel_id: channel,
        group: message_group(delivery, channel, key.as_deref()),
        content: Ok(content),
        data,
    })
}

fn message_group(
    delivery: &ClaimedDelivery,
    channel: uuid::Uuid,
    key: Option<&str>,
) -> Option<(String, crate::store::GroupKeyAction)> {
    let key = key?;
    let mut hash = Sha256::new();
    hash.update(delivery.integration_id.as_bytes());
    hash.update(channel.as_bytes());
    hash.update(key.as_bytes());
    Some((
        hex::encode(hash.finalize()),
        delivery.config.group_key_action,
    ))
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

/// Expressions were checked when they were written, so a compile error here is
/// reported as a failed message rather than trusted away.
fn filter_matches(input: &Delivery, subscription: &Subscription) -> Result<bool, EvalError> {
    match &subscription.filter {
        Some(source) => compile_filter(source)
            .map_err(compile_failure)?
            .matches(input, &BUDGET),
        None => Ok(true),
    }
}

/// Render the shared content, optional grouping key and optional compact JSON
/// message data once, after a filter matches.
fn message_for(
    delivery: &ClaimedDelivery,
    input: &Delivery,
) -> Result<(String, Option<String>, Option<String>), EvalError> {
    let text = match delivery.config.message_expr.as_deref() {
        Some(source) => render(source, input)?,
        None => default_message(delivery),
    };
    if text.contains('\0') {
        return Err(EvalError::Failed("message contains a NUL character".into()));
    }
    let key = delivery
        .config
        .group_key_expr
        .as_deref()
        .map(|expr| render(expr, input))
        .transpose()?;
    if key.as_deref() == Some("") {
        return Err(EvalError::Failed(
            "group_key_expr returned an empty key".into(),
        ));
    }
    let data = delivery
        .config
        .message_data_expr
        .as_deref()
        .map(|source| render_data(source, input))
        .transpose()?;
    Ok((text, key, data))
}

fn render_data(source: &str, input: &Delivery) -> Result<String, EvalError> {
    let value = compile_message_data_expr(source)
        .map_err(compile_failure)?
        .render(input, &BUDGET)?;
    let json =
        serde_json::to_string(&value).map_err(|error| EvalError::Failed(error.to_string()))?;
    if json.len() > BUDGET.max_output_bytes {
        return Err(EvalError::TooLarge(BUDGET.max_output_bytes));
    }
    Ok(json)
}

/// Drains queued deliveries into the message outbox.
pub struct Fanout {
    pub store: Arc<dyn Store>,
    /// Deliveries claimed and evaluated per poll.
    pub concurrency: usize,
    /// How long after receipt a delivery keeps retrying before it fails.
    pub retry_max_age: Duration,
    /// Injectable clock.
    pub now: fn() -> DateTime<Utc>,
}

impl Fanout {
    /// Claim one batch and fan it out. Returns how many deliveries were claimed.
    pub async fn run_once(&self) -> Result<usize, StoreError> {
        self.run_once_with(None).await
    }

    async fn run_once_with(
        &self,
        relay_subscriptions: Option<&Arc<ChannelSubscriptions>>,
    ) -> Result<usize, StoreError> {
        let now = (self.now)();
        let batch = self
            .store
            .claim_due(now, CLAIM_LEASE, self.concurrency.max(1))
            .await?;
        let claimed = batch.len();
        let mut tasks = JoinSet::new();
        for delivery in batch {
            let store = Arc::clone(&self.store);
            let retry_max_age = self.retry_max_age;
            let now_fn = self.now;
            let relay_subscriptions = relay_subscriptions.cloned();
            tasks.spawn(async move {
                if let Err(error) = fan_out(
                    &*store,
                    delivery,
                    retry_max_age,
                    now_fn,
                    relay_subscriptions.as_deref(),
                )
                .await
                {
                    record_forwarder_failure();
                    tracing::warn!(%error, "webhook gateway fan-out could not reach the store");
                }
            });
        }
        while tasks.join_next().await.is_some() {}
        Ok(claimed)
    }

    /// Poll the store until the task is aborted.
    pub async fn run(self) {
        self.run_with(None).await;
    }

    /// Poll the store using relay-backed channel subscriptions when applicable.
    pub async fn run_with_channel_subscriptions(self, subscriptions: Arc<ChannelSubscriptions>) {
        self.run_with(Some(subscriptions)).await;
    }

    async fn run_with(self, relay_subscriptions: Option<Arc<ChannelSubscriptions>>) {
        loop {
            match self.run_once_with(relay_subscriptions.as_ref()).await {
                Ok(0) => tokio::time::sleep(IDLE_POLL).await,
                Ok(_) => {}
                Err(error) => {
                    record_forwarder_failure();
                    tracing::warn!(%error, "webhook gateway fan-out poll failed");
                    tokio::time::sleep(IDLE_POLL).await;
                }
            }
        }
    }
}

async fn fan_out(
    store: &dyn Store,
    delivery: ClaimedDelivery,
    retry_max_age: Duration,
    now: fn() -> DateTime<Utc>,
    relay_subscriptions: Option<&ChannelSubscriptions>,
) -> Result<(), StoreError> {
    let (integration_id, delivery_id, received_at, attempts) = (
        delivery.integration_id,
        delivery.delivery_id.clone(),
        delivery.received_at,
        delivery.attempts,
    );
    let evaluation = evaluate_delivery(store, delivery, relay_subscriptions).await?;

    let outcome = match evaluation {
        Evaluation::Settled(outcome) => outcome,
        Evaluation::Retry(error) if received_at + retry_max_age <= now() => {
            FanoutOutcome::Failed(format!("retry budget exhausted: {error}"))
        }
        Evaluation::Retry(error) => {
            // Leave the row leased; it returns when the lease ends.
            record_fanout(FanoutResult::Retry);
            tracing::warn!(%error, "webhook gateway fan-out deferred");
            return Ok(());
        }
    };
    let result = match &outcome {
        FanoutOutcome::Fanned { messages, .. } | FanoutOutcome::FannedFromRelay { messages } => {
            FanoutResult::Fanned(u64::try_from(messages.len()).unwrap_or(u64::MAX))
        }
        FanoutOutcome::Directed { .. } => FanoutResult::Fanned(1),
        FanoutOutcome::Failed(_) => FanoutResult::Failed,
    };
    match store
        .complete_fanout(integration_id, &delivery_id, attempts, outcome, now())
        .await?
    {
        FanoutCommit::Settled => record_fanout(result),
        // The subscriptions changed under the evaluation; it runs again now.
        FanoutCommit::Stale => record_fanout(FanoutResult::Retry),
        FanoutCommit::Lost => {}
    }
    Ok(())
}

async fn evaluate_delivery(
    store: &dyn Store,
    delivery: ClaimedDelivery,
    relay_subscriptions: Option<&ChannelSubscriptions>,
) -> Result<Evaluation, StoreError> {
    let snapshot = if let Some(source) = relay_subscriptions {
        let Some(integration) = store.integration(delivery.integration_id).await? else {
            return Ok(Evaluation::Settled(FanoutOutcome::Failed(
                "integration missing".into(),
            )));
        };
        if integration.config.delivery_mode == DeliveryMode::ChannelSubscriptions {
            match source
                .snapshot(
                    &integration.community_host,
                    integration.id,
                    delivery.source_agent,
                )
                .await
            {
                Ok(snapshot) => Some(snapshot),
                Err(SignerError::Unavailable(error)) => return Ok(Evaluation::Retry(error)),
                Err(SignerError::Unconfigured(error)) => {
                    return Ok(Evaluation::Settled(FanoutOutcome::Failed(error)));
                }
            }
        } else {
            None
        }
    } else {
        None
    };
    let evaluation = if let Some(Snapshot { rules, .. }) = snapshot.as_ref() {
        let rules = Arc::clone(rules);
        tokio::task::spawn_blocking(move || {
            evaluate_routes(&delivery, rules.rules().map(Route::Channel), |messages| {
                FanoutOutcome::FannedFromRelay { messages }
            })
        })
        .await
    } else {
        let subscriptions = match delivery.config.delivery_mode {
            DeliveryMode::ChannelSubscriptions => {
                store.live_subscriptions(delivery.integration_id).await?
            }
            DeliveryMode::CallerSelectsChannel => Vec::new(),
        };
        tokio::task::spawn_blocking(move || evaluate(&delivery, &subscriptions)).await
    };
    if snapshot.is_some_and(|snapshot| !snapshot.is_current()) {
        return Ok(Evaluation::Retry(
            "channel subscriptions changed during fan-out".into(),
        ));
    }
    Ok(evaluation.unwrap_or_else(|e| Evaluation::Retry(format!("evaluator task failed: {e}"))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        DeliveryState, IntegrationConfig, MemoryStore, MessageKey, Mutation, NewDelivery,
        Operation, Provider, SubscriptionChange, SubscriptionStore, SubscriptionWrite,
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
            mutation: Mutation::PutIntegration {
                registration: None,
                community_host: "acme.communities.example.org".to_owned(),
                provider: Provider::Github,
                config: IntegrationConfig {
                    message_expr: message_expr.map(str::to_owned),
                    message_data_expr: message_data_expr.map(str::to_owned),
                    ..IntegrationConfig::default()
                },
            },
        };
        store.apply(operation, t0()).await.unwrap();
        integration_id
    }

    async fn subscribe(store: &MemoryStore, integration_id: Uuid, filter: Option<&str>) -> Uuid {
        let id = Uuid::new_v4();
        store
            .write_subscription(
                SubscriptionWrite {
                    id,
                    integration_id,
                    revision: 1,
                    change: SubscriptionChange::Put {
                        channel_id: Uuid::new_v4(),
                        filter: filter.map(str::to_owned),
                    },
                },
                t0(),
            )
            .await
            .unwrap();
        id
    }

    async fn deliver(store: &MemoryStore, integration_id: Uuid, id: &str, body: &[u8]) {
        store
            .insert_delivery(NewDelivery {
                integration_id,
                delivery_id: id.to_owned(),
                event_type: "pull_request.opened".to_owned(),
                provider_timestamp: None,
                headers: serde_json::json!({}),
                body: body.to_vec(),
                received_at: t0(),
            })
            .await
            .unwrap();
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

    #[tokio::test]
    async fn deliveries_fan_out_to_matching_subscriptions_with_the_integration_message() {
        let store = Arc::new(MemoryStore::default());
        let opened = Some(r#"payload.action == "opened""#);
        let plain = integration(&store, None, None).await;
        let everything = subscribe(&store, plain, None).await;
        let closed = subscribe(&store, plain, Some(r#"payload.action == "closed""#)).await;
        let broken = subscribe(&store, plain, Some("payload.missing == 1")).await;
        let templated = integration(
            &store,
            Some(r#""PR #" + string(payload.number) + ": " + payload.title"#),
            Some(r#"{"number": payload.number, "title": payload.title}"#),
        )
        .await;
        let shared = [
            subscribe(&store, templated, None).await,
            subscribe(&store, templated, opened).await,
        ];
        let unstorable = integration(&store, Some(r#""x" + payload.nul"#), None).await;
        let nul = subscribe(&store, unstorable, opened).await;
        let oversized = integration(&store, None, Some(r#""x".repeat(20000)"#)).await;
        let too_big = subscribe(&store, oversized, opened).await;
        let unrenderable = integration(&store, None, Some("payload.missing")).await;
        let no_data = subscribe(&store, unrenderable, opened).await;
        let body = br#"{"action":"opened","number":7,"title":"Fix it","nul":"\u0000"}"#;
        for integration_id in [plain, templated, unstorable, oversized, unrenderable] {
            deliver(&store, integration_id, "d-1", body).await;
        }
        deliver(&store, plain, "d-2", b"not json").await;

        let fanout = Fanout {
            store: store.clone(),
            concurrency: 8,
            retry_max_age: Duration::hours(24),
            now: one_second_later,
        };
        assert_eq!(fanout.run_once().await.unwrap(), 6);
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

        for (integration_id, subscription_id) in [(oversized, too_big), (unrenderable, no_data)] {
            let failed = message(integration_id, subscription_id).unwrap();
            assert_eq!(failed.state, DeliveryState::Failed);
            assert_eq!(failed.data, None);
        }

        let bad = store.delivery(plain, "d-2").unwrap();
        assert_eq!(bad.state, DeliveryState::Failed);
        assert_eq!(
            bad.last_error.as_deref(),
            Some("stored payload is not JSON")
        );
    }
}
