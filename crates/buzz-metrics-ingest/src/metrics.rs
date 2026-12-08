//! Closed label vocabulary. No signer, client IP, URL, or client-provided label.
use std::sync::OnceLock;

use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};

#[derive(Clone, Copy)]
pub(crate) enum Outcome {
    Accepted,
    Body,
    Authentication,
    Schema,
    Rate,
    Replay,
    Store,
    Collector,
    Busy,
    Timeout,
}
impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Body => "body",
            Self::Authentication => "authentication",
            Self::Schema => "schema",
            Self::Rate => "rate_limited",
            Self::Replay => "replay",
            Self::Store => "store_unavailable",
            Self::Collector => "collector_unavailable",
            Self::Busy => "busy",
            Self::Timeout => "timeout",
        }
    }
}

pub(crate) fn install() -> Result<PrometheusHandle, &'static str> {
    static HANDLE: OnceLock<Result<PrometheusHandle, &'static str>> = OnceLock::new();
    HANDLE
        .get_or_init(|| {
            PrometheusBuilder::new()
                .set_buckets_for_metric(
                    Matcher::Full("metrics_ingest_request_seconds".into()),
                    &[
                        0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
                    ],
                )
                .map_err(|_| "metrics initialization failed")?
                .install_recorder()
                .map_err(|_| "metrics initialization failed")
        })
        .clone()
}
pub(crate) fn observe(outcome: Outcome, seconds: f64, records: usize) {
    metrics::counter!("metrics_ingest_requests_total", "outcome" => outcome.label()).increment(1);
    metrics::histogram!("metrics_ingest_request_seconds", "outcome" => outcome.label())
        .record(seconds);
    if matches!(outcome, Outcome::Accepted) {
        metrics::counter!("metrics_ingest_records_total").increment(records as u64);
    }
}
