//! Bounded-cardinality Prometheus metrics for the webhook gateway.
//!
//! Every label value is a compile-time `&'static str` from a closed set. No
//! integration id, delivery id, community host, or other request-scoped value
//! is ever used as a label, so cardinality is bounded regardless of traffic.

use chrono::{DateTime, Utc};
use metrics_exporter_prometheus::{BuildError, Matcher, PrometheusBuilder, PrometheusHandle};

/// Install the global metrics recorder and return the render handle.
///
/// The private listener uses the handle to serve `GET /metrics`.
/// Must be called at most once per process, from within a Tokio runtime.
pub fn install() -> Result<PrometheusHandle, BuildError> {
    builder()?.install_recorder()
}

/// The exporter with every histogram's buckets, shared by [`install`] and tests.
fn builder() -> Result<PrometheusBuilder, BuildError> {
    PrometheusBuilder::new()
        .set_buckets_for_metric(
            Matcher::Full("webhook_gateway_forward_seconds".to_owned()),
            &FORWARD_LATENCY_BUCKETS_S,
        )?
        .set_buckets_for_metric(Matcher::Full(QUEUE_AGE.to_owned()), &QUEUE_AGE_BUCKETS_S)
}

/// A local recorder with the production buckets, for tests that drive a worker.
#[cfg(test)]
pub(crate) fn test_recorder() -> (
    metrics_exporter_prometheus::PrometheusRecorder,
    PrometheusHandle,
) {
    let recorder = builder()
        .expect("valid gateway metric buckets")
        .build_recorder();
    let handle = recorder.handle();
    (recorder, handle)
}

const FORWARD_LATENCY_BUCKETS_S: [f64; 10] =
    [0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];

const QUEUE_AGE: &str = "webhook_gateway_queue_age_seconds";

/// From a prompt send to the default 24-hour retry budget, after which an
/// item fails instead of retrying.
const QUEUE_AGE_BUCKETS_S: [f64; 9] = [
    1.0, 5.0, 15.0, 60.0, 300.0, 900.0, 3_600.0, 14_400.0, 86_400.0,
];

/// The worker that settled or re-queued an item.
#[derive(Debug, Clone, Copy)]
pub enum QueueStage {
    /// Turning a verified delivery into channel messages.
    Fanout,
    /// Sending one channel message to its relay.
    Forward,
}

/// Record how long an item had waited since its webhook arrived when an
/// attempt settled it or put it back in the queue. The gateway keeps no
/// queue-depth gauge, so this is the backlog signal: when the relay throttles
/// an integration, the ages of its retries climb toward the retry budget.
///
/// Each sample is the age at one observed attempt, not one per item: an item
/// that retries records once per attempt. Samples come only from attempts, so
/// a stopped worker records nothing while its queue keeps aging. Alert on this
/// histogram together with the attempt counters, so a quiet graph does not
/// read as healthy.
///
/// Settlements record only outcomes the store applied: an attempt whose claim
/// another worker took, or whose result could not be stored, records nothing.
/// A fan-out retry is the exception. It writes nothing and leaves the lease
/// to expire, so it records as soon as evaluation defers, even if another
/// worker has since reclaimed the delivery.
pub fn record_queue_age(
    stage: QueueStage,
    outcome: &'static str,
    received_at: DateTime<Utc>,
    now: DateTime<Utc>,
) {
    let stage = match stage {
        QueueStage::Fanout => "fanout",
        QueueStage::Forward => "forward",
    };
    let seconds = (now - received_at).num_milliseconds().max(0) as f64 / 1000.0;
    metrics::histogram!(QUEUE_AGE, "stage" => stage, "outcome" => outcome).record(seconds);
}

/// How one forward attempt ended.
#[derive(Debug, Clone, Copy)]
pub enum ForwardResult {
    Accepted,
    Failed,
    Retry,
}

impl ForwardResult {
    /// The `outcome` label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Failed => "failed",
            Self::Retry => "retry",
        }
    }
}

/// Record one forward attempt and, when the relay was contacted, its
/// round-trip latency.
pub fn record_forward(result: ForwardResult, seconds: Option<f64>) {
    metrics::counter!("webhook_gateway_forward_total", "outcome" => result.label()).increment(1);
    if let Some(seconds) = seconds {
        metrics::histogram!("webhook_gateway_forward_seconds").record(seconds);
    }
}

/// How fanning out one delivery ended.
#[derive(Debug, Clone, Copy)]
pub enum FanoutResult {
    /// Settled into this many messages (failed ones included).
    Fanned(u64),
    Failed,
    Retry,
}

impl FanoutResult {
    /// The `outcome` label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Fanned(_) => "fanned",
            Self::Failed => "failed",
            Self::Retry => "retry",
        }
    }
}

/// Record one delivery fan-out.
pub fn record_fanout(result: FanoutResult) {
    if let FanoutResult::Fanned(messages) = result {
        metrics::counter!("webhook_gateway_fanout_messages_total").increment(messages);
    }
    metrics::counter!("webhook_gateway_fanout_total", "outcome" => result.label()).increment(1);
}

/// Record a fan-out poll or settlement that could not reach the store.
pub fn record_fanout_failure() {
    metrics::counter!("webhook_gateway_fanout_failures_total").increment(1);
}

/// Record a forwarder poll or settlement that could not reach the store.
pub fn record_forwarder_failure() {
    metrics::counter!("webhook_gateway_forwarder_failures_total").increment(1);
}

/// Why a readiness probe reported not-ready.
#[derive(Debug, Clone, Copy)]
pub enum ReadinessFailure {
    /// The process is draining and no longer accepting traffic.
    NotAccepting,
    /// The store readiness check failed.
    Store,
}

/// Record a readiness-probe failure by cause.
pub fn record_readiness_failure(cause: ReadinessFailure) {
    let label = match cause {
        ReadinessFailure::NotAccepting => "not_accepting",
        ReadinessFailure::Store => "store",
    };
    metrics::counter!("webhook_gateway_readiness_failures_total", "cause" => label).increment(1);
}

/// How an intake request ended. Every label is a compile-time constant.
#[derive(Debug, Clone, Copy)]
pub enum IntakeOutcome {
    Queued,
    Duplicate,
    NotFound,
    Disabled,
    PendingSecret,
    Invalid,
    Unauthorized,
    RateLimited,
    Unavailable,
}

/// Record the outcome of one `POST /v1/webhooks/{id}` request.
pub fn record_intake(outcome: IntakeOutcome) {
    let label = match outcome {
        IntakeOutcome::Queued => "queued",
        IntakeOutcome::Duplicate => "duplicate",
        IntakeOutcome::NotFound => "not_found",
        IntakeOutcome::Disabled => "disabled",
        IntakeOutcome::PendingSecret => "pending_secret",
        IntakeOutcome::Invalid => "invalid",
        IntakeOutcome::Unauthorized => "unauthorized",
        IntakeOutcome::RateLimited => "rate_limited",
        IntakeOutcome::Unavailable => "unavailable",
    };
    metrics::counter!("webhook_gateway_intake_total", "outcome" => label).increment(1);
}

/// What became of the entries a delivery's `mentions_expr` produced.
#[derive(Debug, Clone, Copy)]
pub enum MentionOutcome {
    /// Was stored to become a `p` tag. A message that is sent as an edit
    /// drops its tags when it is signed.
    Tagged,
    /// Was neither a pubkey nor an `npub`.
    Invalid,
    /// Was sent to a remote signer that signed no `p` tags. Counted per
    /// signed event, so a resigned retry counts again.
    DroppedBySigner,
}

/// Record `count` mention entries with one outcome.
pub fn record_mentions(outcome: MentionOutcome, count: usize) {
    if count == 0 {
        return;
    }
    let label = match outcome {
        MentionOutcome::Tagged => "tagged",
        MentionOutcome::Invalid => "invalid",
        MentionOutcome::DroppedBySigner => "dropped_by_signer",
    };
    metrics::counter!("webhook_gateway_mentions_total", "outcome" => label)
        .increment(u64::try_from(count).unwrap_or(u64::MAX));
}

/// Record a retention-reaper sweep failure.
pub fn record_reaper_failure() {
    metrics::counter!("webhook_gateway_reaper_failures_total").increment(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    // The global recorder installs once per process, so one test owns the
    // install and exercises every helper.
    #[test]
    fn recorder_renders_bounded_series() {
        let handle = install().expect("recorder installs exactly once per test process");
        record_readiness_failure(ReadinessFailure::NotAccepting);
        record_readiness_failure(ReadinessFailure::Store);
        record_reaper_failure();
        record_intake(IntakeOutcome::Queued);
        record_intake(IntakeOutcome::Unauthorized);
        record_forward(ForwardResult::Accepted, Some(0.05));
        record_forward(ForwardResult::Retry, Some(2.0));
        record_forward(ForwardResult::Failed, None);
        record_forwarder_failure();
        record_fanout_failure();
        record_fanout(FanoutResult::Fanned(2));
        record_fanout(FanoutResult::Retry);
        record_mentions(MentionOutcome::Invalid, 1);
        record_mentions(MentionOutcome::DroppedBySigner, 1);
        let t0 = DateTime::<Utc>::UNIX_EPOCH;
        record_queue_age(
            QueueStage::Forward,
            "retry",
            t0,
            t0 + chrono::Duration::seconds(2),
        );
        let rendered = handle.render();
        for needle in [
            "webhook_gateway_readiness_failures_total",
            "webhook_gateway_reaper_failures_total",
            "webhook_gateway_intake_total",
            "webhook_gateway_forward_total",
            "webhook_gateway_forward_seconds",
            "webhook_gateway_forwarder_failures_total",
            "webhook_gateway_queue_age_seconds",
            "webhook_gateway_fanout_failures_total",
            "webhook_gateway_fanout_total",
            "webhook_gateway_fanout_messages_total",
            "webhook_gateway_mentions_total",
            "outcome=\"fanned\"",
            "outcome=\"accepted\"",
            "outcome=\"retry\"",
            "cause=\"not_accepting\"",
            "cause=\"store\"",
            "outcome=\"queued\"",
            "outcome=\"unauthorized\"",
            "outcome=\"dropped_by_signer\"",
        ] {
            assert!(rendered.contains(needle), "missing {needle}: {rendered}");
        }
    }
}
