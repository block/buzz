//! Prometheus metrics: recorder setup, upkeep task, and HTTP middleware.
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────┐
//! │  metrics-rs facade (metrics::counter!, histogram!, etc.) │
//! │         ↓                                                │
//! │  PrometheusBuilder → HTTP listener on :9102              │
//! │         ↓                                                │
//! │  GET /metrics → Prometheus text format                   │
//! └──────────────────────────────────────────────────────────┘
//! ```
//!
//! Framework metrics (`http_requests_total`, `http_request_latency_ms`) are
//! recorded by [`track_metrics`] middleware on the app router. Buzz-specific
//! metrics are recorded inline at their call sites.

use std::time::{Duration, Instant};

use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
};
use metrics_exporter_prometheus::{BuildError, Matcher, PrometheusBuilder};
use metrics_util::MetricKindMask;

/// The fixed method label for the WebSocket NIP-42 challenge lifecycle.
pub(crate) const AUTH_METHOD_NIP42: &str = "nip42";

/// Bounded terminal results for one WebSocket authentication attempt.
///
/// Keep this enum free of user-controlled or error-string values. Rollout
/// analysis relies on these labels having a small, stable cardinality.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AuthOutcome {
    Success,
    Invalid,
    Banned,
    BanCheckError,
    AllowlistCheckError,
    AllowlistDenied,
    RelayMembershipCheckError,
    NotRelayMember,
    /// NIP-FI key pairing mismatch: the NIP-42 key differs from the asserted key.
    PairingMismatch,
    /// Shed by the AUTH concurrency cap (`buzz.relay.concurrency.auth`).
    ConcurrencyLimit,
    Timeout,
    Disconnect,
    Shutdown,
}

impl AuthOutcome {
    pub(crate) const ALL: [Self; 13] = [
        Self::Success,
        Self::Invalid,
        Self::Banned,
        Self::BanCheckError,
        Self::AllowlistCheckError,
        Self::AllowlistDenied,
        Self::RelayMembershipCheckError,
        Self::NotRelayMember,
        Self::PairingMismatch,
        Self::ConcurrencyLimit,
        Self::Timeout,
        Self::Disconnect,
        Self::Shutdown,
    ];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Invalid => "invalid",
            Self::Banned => "banned",
            Self::BanCheckError => "ban_check_error",
            Self::AllowlistCheckError => "allowlist_check_error",
            Self::AllowlistDenied => "allowlist_denied",
            Self::RelayMembershipCheckError => "relay_membership_check_error",
            Self::NotRelayMember => "not_relay_member",
            Self::PairingMismatch => "pairing_mismatch",
            Self::ConcurrencyLimit => "concurrency_limit",
            Self::Timeout => "timeout",
            Self::Disconnect => "disconnect",
            Self::Shutdown => "shutdown",
        }
    }
}

/// Bounded state of an AUTH frame received after the issued challenge had
/// already reached a terminal. These frames are protocol misuse, not recovery
/// lifecycles, and therefore stay outside rollout-gating attempts/outcomes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AuthPostTerminalState {
    Authenticated,
    Failed,
}

impl AuthPostTerminalState {
    pub(crate) const ALL: [Self; 2] = [Self::Authenticated, Self::Failed];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Authenticated => "authenticated",
            Self::Failed => "failed",
        }
    }
}

/// HTTP latency buckets (milliseconds) — only for `http_request_latency_ms`.
const LATENCY_BUCKETS_MS: [f64; 11] = [
    5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0,
];

/// Seconds-scale buckets for internal processing histograms (event, search, audit).
const DURATION_BUCKETS_S: [f64; 10] = [0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0];

/// Datastore operation buckets: [`DURATION_BUCKETS_S`] plus edges between 1s
/// and 30s. They add resolution around the default writer acquire timeout
/// (3s), lock timeout (5s) and event read deadline (20s). With the shared
/// edges, every sample from 1s to 5s fell in one bucket and nothing above 5s
/// had a finite bucket.
const DB_OPERATION_DURATION_BUCKETS_S: [f64; 15] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 3.0, 5.0, 10.0, 20.0, 30.0,
];

/// Readiness buckets concentrate resolution near the two-second failure budget.
const READINESS_DURATION_BUCKETS_S: [f64; 15] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5,
];

/// Pool checkout buckets: dense around normal sub-100ms waits, with explicit
/// coverage of the reader's 150ms and writer's default three-second budgets.
const DB_POOL_ACQUIRE_DURATION_BUCKETS_S: [f64; 9] =
    [0.001, 0.005, 0.01, 0.025, 0.05, 0.15, 0.5, 1.0, 3.0];
const DB_POOL_ACQUIRE_DURATION_UNIT: metrics::Unit = metrics::Unit::Seconds;

/// Writer pool/session buckets preserve sub-millisecond setup while retaining
/// seconds-scale failures in the final bucket.
const DB_CONNECTION_STEP_DURATION_BUCKETS_S: [f64; 10] = [
    0.0001, 0.0005, 0.001, 0.005, 0.01, 0.05, 0.15, 0.5, 1.0, 3.0,
];

/// Seconds-scale buckets for Git hydration and pack streams.
const GIT_DURATION_BUCKETS_S: [f64; 13] = [
    0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0,
];

/// Media build buckets: thumbnails and medium take tens to hundreds of
/// milliseconds, and an animated emoji up to a few seconds.
const MEDIA_BUILD_BUCKETS_S: [f64; 12] = [
    0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 3.0, 5.0, 10.0, 30.0,
];

/// Mesh dial and reconcile-pass buckets. A pass dials peers serially, so a
/// large or stale peer table can stretch it to minutes; the default
/// five-second ceiling would hide exactly the stall these exist to show.
const MESH_DURATION_BUCKETS_S: [f64; 14] = [
    0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0,
];

/// Byte buckets for hydrated repositories and streamed clone/fetch responses.
const GIT_BYTES_BUCKETS: [f64; 9] = [
    0.0,
    64.0 * 1024.0,
    1024.0 * 1024.0,
    10.0 * 1024.0 * 1024.0,
    50.0 * 1024.0 * 1024.0,
    100.0 * 1024.0 * 1024.0,
    250.0 * 1024.0 * 1024.0,
    500.0 * 1024.0 * 1024.0,
    1024.0 * 1024.0 * 1024.0,
];

/// Pack-count buckets bounded by the manifest's maximum pack count.
const GIT_PACK_BUCKETS: [f64; 9] = [0.0, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0];

/// Seconds buckets for search latency, per backend.
const SEARCH_DURATION_BUCKETS_S: [f64; 12] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 0.75, 1.0, 2.0, 5.0, 10.0,
];

/// Seconds buckets for message-to-search visibility, dense from one second
/// to the two-minute alert target and up to the five-minute probe deadline
/// (a probe that gives up records at least that), with one edge past it.
const SEARCH_VISIBILITY_BUCKETS_S: [f64; 16] = [
    0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 20.0, 30.0, 45.0, 60.0, 90.0, 120.0, 180.0, 240.0, 300.0, 600.0,
];

/// Ratio buckets for the shadow search's top-hit overlap.
const SEARCH_OVERLAP_BUCKETS: [f64; 11] = [0.0, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0];

/// Byte buckets for `buzz_event_payload_bytes`: a short chat message, a long
/// one, rendered integration text, and the relay's default frame limit.
/// The histogram counts accepted submissions, the same set as
/// `buzz_events_stored_total`. A resent event that is already stored is
/// accepted as a duplicate and records again, so the sum is accepted
/// submission volume, not unique bytes stored.
const EVENT_PAYLOAD_BYTES_BUCKETS: [f64; 9] = [
    256.0,
    1024.0,
    4.0 * 1024.0,
    16.0 * 1024.0,
    64.0 * 1024.0,
    128.0 * 1024.0,
    256.0 * 1024.0,
    512.0 * 1024.0,
    1024.0 * 1024.0,
];

/// Integer-count buckets for fan-out recipient histograms.
const FANOUT_BUCKETS: [f64; 9] = [0.0, 1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 500.0, 1000.0];

const AUDIT_LOG_BATCH_SIZE_BUCKETS: [f64; 8] = [1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0];

fn configured_prometheus_builder(
    gauge_idle_timeout_secs: u64,
) -> Result<PrometheusBuilder, BuildError> {
    let builder = PrometheusBuilder::new()
        // Remove gauge series that the relay intentionally stops emitting.
        .idle_timeout(
            MetricKindMask::GAUGE,
            Some(Duration::from_secs(gauge_idle_timeout_secs)),
        )
        // Per-metric buckets: ms for HTTP latency, seconds for internal processing.
        .set_buckets_for_metric(
            Matcher::Full("http_request_latency_ms".to_owned()),
            &LATENCY_BUCKETS_MS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_search_duration_seconds".to_owned()),
            &SEARCH_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full(buzz_search::indexer::VISIBILITY_HISTOGRAM.to_owned()),
            &SEARCH_VISIBILITY_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_search_shadow_overlap_ratio".to_owned()),
            &SEARCH_OVERLAP_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_git_hydrate_seconds".to_owned()),
            &GIT_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_git_upload_pack_stream_seconds".to_owned()),
            &GIT_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_git_pack_cache_populate_seconds".to_owned()),
            &GIT_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_git_pack_cache_population_wait_seconds".to_owned()),
            &GIT_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_git_pack_compaction_seconds".to_owned()),
            &GIT_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_readiness_check_duration_seconds".to_owned()),
            &READINESS_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_media_build_seconds".to_owned()),
            &MEDIA_BUILD_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_redis_ping_seconds".to_owned()),
            &READINESS_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_db_pool_acquire_duration_seconds".to_owned()),
            &DB_POOL_ACQUIRE_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_db_connection_step_duration_seconds".to_owned()),
            &DB_CONNECTION_STEP_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_git_hydrate_bytes".to_owned()),
            &GIT_BYTES_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_git_upload_pack_stream_bytes".to_owned()),
            &GIT_BYTES_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_git_pack_compaction_bytes".to_owned()),
            &GIT_BYTES_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_git_hydrate_packs".to_owned()),
            &GIT_PACK_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_git_pack_compaction_packs_before".to_owned()),
            &GIT_PACK_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_git_pack_compaction_packs_after".to_owned()),
            &GIT_PACK_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full(buzz_relay_mesh::telemetry::DIAL_DURATION_SECONDS.to_owned()),
            &MESH_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full(buzz_relay_mesh::telemetry::RECONCILE_PASS_SECONDS.to_owned()),
            &MESH_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_db_operation_duration_seconds".to_owned()),
            &DB_OPERATION_DURATION_BUCKETS_S,
        )?
        .set_buckets_for_metric(Matcher::Suffix("_seconds".to_owned()), &DURATION_BUCKETS_S)?
        .set_buckets_for_metric(
            Matcher::Full("buzz_fanout_recipients".to_owned()),
            &FANOUT_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_event_payload_bytes".to_owned()),
            &EVENT_PAYLOAD_BYTES_BUCKETS,
        )?
        .set_buckets_for_metric(
            Matcher::Full("buzz_audit_log_batch_size".to_owned()),
            &AUDIT_LOG_BATCH_SIZE_BUCKETS,
        )?;
    Ok(builder)
}

/// A bounded class of metrics installation failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MetricsInstallFailure {
    /// The Prometheus listener could not bind.
    Bind,
    /// Another component already installed a global recorder.
    RecorderConflict,
    /// The exporter could not be built for another reason.
    ExporterBuild,
}

/// An error returned while installing Prometheus metrics.
#[derive(Debug, thiserror::Error)]
pub enum MetricsInstallError {
    /// Prometheus exporter construction failed.
    #[error("failed to build Prometheus exporter: {0}")]
    Build(#[source] BuildError),
    /// Another component already installed the process-global recorder.
    #[error("the global metrics recorder is already installed")]
    RecorderConflict,
}

impl MetricsInstallError {
    /// Return the secret-safe lifecycle classification.
    pub const fn failure(&self) -> MetricsInstallFailure {
        match self {
            Self::Build(BuildError::FailedToCreateHTTPListener(_)) => MetricsInstallFailure::Bind,
            Self::Build(_) => MetricsInstallFailure::ExporterBuild,
            Self::RecorderConflict => MetricsInstallFailure::RecorderConflict,
        }
    }
}

/// Try to install the global metrics recorder and spawn the Prometheus HTTP exporter.
///
/// `build()` returns the recorder + exporter future and internally spawns
/// the upkeep task, so no separate upkeep call is needed.
///
/// Must be called from within a Tokio runtime.
/// Listener and global-recorder failures are returned rather than panicking.
/// A later exporter exit remains detached from relay service; external scrape
/// coverage is authoritative for exporter availability.
pub fn try_install(port: u16, gauge_idle_timeout_secs: u64) -> Result<(), MetricsInstallError> {
    let (recorder, exporter) = configured_prometheus_builder(gauge_idle_timeout_secs)
        .map_err(MetricsInstallError::Build)?
        .with_http_listener(([0, 0, 0, 0], port))
        .build()
        .map_err(MetricsInstallError::Build)?;

    metrics::set_global_recorder(recorder)
        .map_err(|_error| MetricsInstallError::RecorderConflict)?;
    describe_readiness_metrics();
    describe_community_admission_metrics();
    describe_db_pool_metrics();
    describe_redis_metrics();
    describe_media_metrics();
    describe_auth_metrics();
    describe_ws_read_metrics();
    metrics::describe_counter!(
        "buzz_read_state_signals_total",
        "Read-state signals by outcome: sent to a person's connections, failed to reach the other nodes, or coalesced into one already about to be sent"
    );
    metrics::describe_counter!(
        DEPRECATED_REQUESTS_METRIC,
        "Requests to HTTP endpoints listed in docs/deprecations.md, by endpoint, whether answered or refused"
    );
    crate::startup_steps::describe_metrics();
    buzz_relay_mesh::telemetry::describe_metrics();
    initialize_auth_metric_series();
    initialize_ws_read_metric_series();
    initialize_partition_audit_metric_series();
    initialize_deprecated_request_series();
    tokio::spawn(exporter);
    Ok(())
}

/// Install the global metrics recorder and spawn the Prometheus HTTP exporter.
///
/// This compatibility entry point preserves the original panic-on-failure API.
/// New startup code should use [`try_install`] to report typed failures.
pub fn install(port: u16, gauge_idle_timeout_secs: u64) {
    try_install(port, gauge_idle_timeout_secs)
        .unwrap_or_else(|error| panic!("metrics exporter must install exactly once: {error}"));
}

/// Register the frozen readiness and dependency-diagnostic metric descriptions.
///
/// The two `buzz_readiness_*` probe families describe local process lifecycle.
/// The dependency families keep their names for dashboard continuity but are
/// published by the per-pod dependency sampler, not by the Kubernetes probe or
/// by an `/_status` request — a shared-dependency failure no longer deroutes
/// the pod, and nobody has to read the endpoint for the metrics to move.
pub(crate) fn describe_readiness_metrics() {
    metrics::describe_counter!(
        "buzz_readiness_checks_total",
        "Kubernetes health-listener readiness probes by lifecycle reason (ready, shutting_down)"
    );
    metrics::describe_counter!(
        "buzz_readiness_dependency_checks_total",
        "Completed dependency-sampler attempts by dependency and bounded outcome"
    );
    metrics::describe_histogram!(
        "buzz_readiness_check_duration_seconds",
        metrics::Unit::Seconds,
        "Completed dependency-sampler check duration without outcome label multiplication"
    );
    metrics::describe_gauge!(
        "buzz_readiness_state",
        "Latest private readiness-probe observation, where 1 is ready and 0 is shutting down"
    );
    metrics::describe_gauge!(
        "buzz_readiness_dependency_sample_completed_timestamp_seconds",
        "Unix time the cached /_status dependency report completed, absent until the first sample completes; sampler completion advances it and the publisher re-emits it"
    );
}

/// Register the bounded community-admission contract.
pub(crate) fn describe_community_admission_metrics() {
    metrics::describe_counter!(
        "buzz_community_admission_checks_total",
        "Durable community-active checks at socket admission by bounded outcome"
    );
}

/// Register the shared Redis command-connection probe.
pub(crate) fn describe_redis_metrics() {
    metrics::describe_histogram!(
        "buzz_redis_ping_seconds",
        metrics::Unit::Seconds,
        "Round trip of a periodic PING on the shared Redis command connection, including time queued behind other commands"
    );
    metrics::describe_counter!(
        "buzz_redis_ping_failures_total",
        "Periodic PINGs on the shared Redis command connection that failed or timed out"
    );
}

/// Register the media upload, read and build metrics.
pub(crate) fn describe_media_metrics() {
    metrics::describe_counter!(
        "buzz_media_upload_usage_total",
        "Accepted image uploads by the usage their auth event names"
    );
    metrics::describe_counter!(
        "buzz_media_reads_total",
        "Media GET and HEAD requests by variant and how they were answered"
    );
    metrics::describe_histogram!(
        "buzz_media_build_seconds",
        metrics::Unit::Seconds,
        "Wall time to produce and store media, by build: the upload pass or a variant built on request"
    );
}

/// PING the shared Redis command connection once and record the round trip.
///
/// Every Redis command shares that connection, so the round trip is the
/// delay an ordinary command sees right now. Bounded by the connection's
/// connect and response timeouts.
pub async fn probe_redis_command_connection(connection: &buzz_pubsub::RedisConnection) {
    let started = std::time::Instant::now();
    let ping = redis::cmd("PING")
        .query_async::<String>(&mut connection.clone())
        .await;
    match ping {
        Ok(_) => record_redis_ping(Some(started.elapsed())),
        Err(error) => {
            tracing::warn!(%error, "Redis PING probe failed");
            record_redis_ping(None);
        }
    }
}

/// Record one probe result: the round trip, or `None` for a failure.
fn record_redis_ping(round_trip: Option<Duration>) {
    match round_trip {
        Some(elapsed) => {
            metrics::histogram!("buzz_redis_ping_seconds").record(elapsed.as_secs_f64())
        }
        None => metrics::counter!("buzz_redis_ping_failures_total").increment(1),
    }
}

/// Register the frozen operation-aware pool-acquisition contract.
pub(crate) fn describe_db_pool_metrics() {
    metrics::describe_counter!(
        "buzz_db_pool_acquire_started_total",
        "Database pool checkout starts by valid pool role and operation"
    );
    metrics::describe_histogram!(
        "buzz_db_pool_acquire_duration_seconds",
        DB_POOL_ACQUIRE_DURATION_UNIT,
        "Database pool checkout duration by valid pool role and operation"
    );
    metrics::describe_counter!(
        "buzz_db_pool_acquire_attempts_total",
        "Database pool checkout terminals by valid pool role, operation, and outcome"
    );
    metrics::describe_gauge!(
        "buzz_db_pool_waiters",
        "Current tracked-operation database pool checkout attempts in progress by valid pool role and operation"
    );
    metrics::describe_counter!(
        "buzz_db_connection_step_started_total",
        "Writer connection setup phase starts by fixed pool role and step"
    );
    metrics::describe_counter!(
        "buzz_db_connection_step_attempts_total",
        "Writer connection setup terminals by fixed pool role, step, and outcome"
    );
    metrics::describe_histogram!(
        "buzz_db_connection_step_duration_seconds",
        metrics::Unit::Seconds,
        "Writer connection setup phase duration by fixed pool role and step"
    );
    metrics::describe_gauge!(
        "buzz_db_pool_connections",
        "Current Postgres pool connections by physical pool role and bounded utilization state"
    );
    metrics::describe_gauge!(
        "buzz_db_pool_max_connections",
        "Maximum Postgres pool connections by physical pool role"
    );
    metrics::describe_gauge!(
        "buzz_db_pool_configured",
        "Whether a physical Postgres pool role is configured, where 1 is configured and 0 is not configured"
    );
    metrics::describe_counter!(
        "buzz_db_pool_lifetime_retired_total",
        "Postgres pool connections closed on release at their jittered lifetime retirement point, by pool role (writer, reader, audit, search_indexer)"
    );
}

/// Named utilization snapshots for every physical Postgres pool role.
pub struct DbPoolMetricsInput {
    /// Primary writer pool utilization.
    pub writer: buzz_db::DbPoolStats,
    /// Optional read-replica pool utilization.
    pub reader: Option<buzz_db::DbPoolStats>,
    /// Optional audit pool utilization.
    pub audit: Option<buzz_db::DbPoolStats>,
    /// Search pool utilization.
    pub search: buzz_db::DbPoolStats,
    /// Optional dedicated primary search pool utilization.
    pub search_primary: Option<buzz_db::DbPoolStats>,
    /// Optional search indexer pool utilization (configured with OpenSearch;
    /// empty unless this relay holds the indexer lease).
    pub search_indexer: Option<buzz_db::DbPoolStats>,
}

/// Record fixed-cardinality utilization for every physical Postgres pool role.
///
/// Optional roles emit zero-valued utilization when absent so the unified
/// scrape always contains a fixed set of roles, each with two utilization states,
/// one maximum-capacity series, and one configured series. The original writer and reader gauges
/// are also emitted unchanged for dashboard compatibility.
pub fn record_db_pool_metrics(input: DbPoolMetricsInput) {
    let DbPoolMetricsInput {
        writer,
        reader,
        audit,
        search,
        search_primary,
        search_indexer,
    } = input;
    let pools = [
        Some(writer),
        reader,
        audit,
        Some(search),
        search_primary,
        search_indexer,
    ];
    for (role, stats) in buzz_db::DbPoolRole::ALL.into_iter().zip(pools) {
        let role = role.as_str();
        let configured = stats.is_some();
        let stats = stats.unwrap_or(buzz_db::DbPoolStats {
            size: 0,
            idle: 0,
            max: 0,
        });
        metrics::gauge!("buzz_db_pool_configured", "pool_role" => role).set(if configured {
            1.0
        } else {
            0.0
        });
        for (state, value) in [("idle", stats.idle), ("active", stats.active())] {
            metrics::gauge!(
                "buzz_db_pool_connections",
                "pool_role" => role,
                "state" => state,
            )
            .set(value as f64);
        }
        metrics::gauge!("buzz_db_pool_max_connections", "pool_role" => role).set(stats.max as f64);
    }

    metrics::gauge!("buzz_db_pool_size").set(writer.size as f64);
    metrics::gauge!("buzz_db_pool_idle").set(writer.idle as f64);
    metrics::gauge!("buzz_db_pool_active").set(writer.active() as f64);
    metrics::gauge!("buzz_db_pool_max").set(writer.max as f64);

    if let Some(reader) = reader {
        metrics::gauge!("buzz_db_read_pool_size").set(reader.size as f64);
        metrics::gauge!("buzz_db_read_pool_idle").set(reader.idle as f64);
        metrics::gauge!("buzz_db_read_pool_active").set(reader.active() as f64);
        metrics::gauge!("buzz_db_read_pool_max").set(reader.max as f64);
    }
}

/// Register the bounded WebSocket authentication metric contract.
pub(crate) fn describe_auth_metrics() {
    metrics::describe_counter!(
        "buzz_auth_attempts_total",
        "NIP-42 challenge lifecycles issued to WebSocket clients by bounded method"
    );
    metrics::describe_counter!(
        "buzz_auth_outcomes_total",
        "WebSocket authentication attempts by bounded method and terminal outcome"
    );
    metrics::describe_histogram!(
        "buzz_auth_duration_seconds",
        metrics::Unit::Seconds,
        "WebSocket authentication attempt duration by bounded method and terminal outcome"
    );
    metrics::describe_gauge!(
        "buzz_ws_authenticated_connections_active",
        "Current WebSocket connections that completed authentication on this pod"
    );
    metrics::describe_counter!(
        "buzz_auth_post_terminal_frames_total",
        "AUTH frames received after the issued challenge reached a terminal, by bounded state"
    );
}

/// Publish zero-valued authentication series at process start.
///
/// Counters are never idle-evicted by the configured recorder. The active
/// gauge is refreshed alongside the other lifecycle-relative gauges in
/// `main.rs`, so a quiet healthy pod remains distinguishable from a missing
/// scrape target without racing its increments and decrements.
pub(crate) fn initialize_auth_metric_series() {
    metrics::counter!(
        "buzz_auth_attempts_total",
        "method" => AUTH_METHOD_NIP42
    )
    .increment(0);
    for outcome in AuthOutcome::ALL {
        metrics::counter!(
            "buzz_auth_outcomes_total",
            "method" => AUTH_METHOD_NIP42,
            "outcome" => outcome.as_str()
        )
        .increment(0);
        // Register the fixed-label histogram without recording a fake sample.
        // Prometheus then exports zero buckets, `_sum`, and `_count` at boot.
        let _ = metrics::histogram!(
            "buzz_auth_duration_seconds",
            "method" => AUTH_METHOD_NIP42,
            "outcome" => outcome.as_str()
        );
    }
    for state in AuthPostTerminalState::ALL {
        metrics::counter!(
            "buzz_auth_post_terminal_frames_total",
            "state" => state.as_str()
        )
        .increment(0);
    }
    metrics::gauge!("buzz_ws_authenticated_connections_active").set(0.0);
}

/// The `type` label of each WebSocket read counted by [`record_ws_read`].
const WS_READ_TYPES: [&str; 3] = ["req", "count", "sync"];

/// Register the WebSocket read counter.
fn describe_ws_read_metrics() {
    metrics::describe_counter!(
        "buzz_ws_reads_total",
        "WebSocket REQ (including NIP-AR sync) and COUNT frames received, by type, whatever the log level"
    );
    metrics::describe_counter!(
        "buzz_reads_total",
        "HTTP /query and /count reads and WebSocket REQ, COUNT and sync reads, by transport, actor_type (agent, human, unknown) and filter shape"
    );
    metrics::describe_histogram!(
        "buzz_ws_read_seconds",
        metrics::Unit::Seconds,
        "WebSocket REQ, sync and COUNT reads from handler start to their end (REQ: EOSE queued; sync: initial set; COUNT: total sent), by type, outcome and reason, whatever the log level"
    );
}

/// Export every WebSocket read series and every read-attribution series at zero.
fn initialize_ws_read_metric_series() {
    for kind in WS_READ_TYPES {
        metrics::counter!("buzz_ws_reads_total", "type" => kind).increment(0);
    }
    for transport in READ_TRANSPORTS {
        for actor in ACTOR_TYPES {
            for shape in ReadShape::ALL {
                record_reads(transport, actor, shape, 0);
            }
        }
    }
}

/// The `transport` label of [`record_read`].
const READ_TRANSPORTS: [&str; 2] = ["http", "ws"];

/// Every `actor_type` label value: see [`actor_type`].
const ACTOR_TYPES: [&str; 3] = ["agent", "human", "unknown"];

/// The `actor_type` metric label for a caller. `agent`: admitted with an
/// agent owner (a verified NIP-OA tag or NIP-FI agent token, or on a socket
/// the stored owner). `human`: admitted without one. `unknown`: not yet
/// admitted. Metric-labeling only, never used for authorization.
pub(crate) const fn actor_type(admitted_agent: Option<bool>) -> &'static str {
    match admitted_agent {
        Some(true) => "agent",
        Some(false) => "human",
        None => "unknown",
    }
}

/// The `shape` label of a read: the most specific tag any of its filters
/// selects on, in this order. `mentions`: `#p`. `dtag`: `#d`. `etag_atag`:
/// `#e` or `#a`. `channel`: `#h`. `other`: none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ReadShape {
    Mentions,
    Dtag,
    EtagAtag,
    Channel,
    Other,
}

impl ReadShape {
    const ALL: [Self; 5] = [
        Self::Mentions,
        Self::Dtag,
        Self::EtagAtag,
        Self::Channel,
        Self::Other,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Mentions => "mentions",
            Self::Dtag => "dtag",
            Self::EtagAtag => "etag_atag",
            Self::Channel => "channel",
            Self::Other => "other",
        }
    }

    /// The shape of one filter's single-letter tag name.
    const fn of_tag(tag: char) -> Self {
        match tag {
            'p' => Self::Mentions,
            'd' => Self::Dtag,
            'e' | 'a' => Self::EtagAtag,
            'h' => Self::Channel,
            _ => Self::Other,
        }
    }

    /// The shape of a read made of parsed `filters`.
    pub(crate) fn of_filters(filters: &[nostr::Filter]) -> Self {
        filters
            .iter()
            .flat_map(|filter| filter.generic_tags.keys())
            .map(|tag| Self::of_tag(tag.as_char()))
            .min()
            .unwrap_or(Self::Other)
    }

    /// The shape of raw JSON filters, by their `#x` keys.
    pub(crate) fn of_raw<'a>(filters: impl IntoIterator<Item = &'a serde_json::Value>) -> Self {
        Self::of_names(
            filters
                .into_iter()
                .filter_map(serde_json::Value::as_object)
                .flat_map(|filter| filter.keys())
                .filter_map(|key| key.strip_prefix('#')),
        )
    }

    /// The shape of a parsed NIP-AR sync: its channels plus its predicates.
    pub(crate) fn of_sync(sync: &buzz_core::artifact_sync::ArtifactSyncFilter) -> Self {
        Self::of_names(sync.tags.iter().map(|(name, _)| name.as_str())).min(Self::Channel)
    }

    /// The most specific shape among tag names; only single letters count.
    fn of_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Self {
        names
            .into_iter()
            .filter_map(|name| {
                let mut letters = name.chars();
                match (letters.next(), letters.next()) {
                    (Some(tag), None) => Some(Self::of_tag(tag)),
                    _ => None,
                }
            })
            .min()
            .unwrap_or(Self::Other)
    }
}

fn record_reads(transport: &'static str, actor: &'static str, shape: ReadShape, n: u64) {
    metrics::counter!(
        "buzz_reads_total",
        "transport" => transport,
        "actor_type" => actor,
        "shape" => shape.as_str(),
    )
    .increment(n);
}

/// Count one read (an HTTP `/query` or `/count`, or a WebSocket REQ, COUNT
/// or sync) by `transport`, the caller's [`actor_type`] and its [`ReadShape`].
/// Every label is a fixed set, so the counter has 30 series.
pub(crate) fn record_read(transport: &'static str, actor: &'static str, shape: ReadShape) {
    record_reads(transport, actor, shape, 1);
}

/// Count one parsed WebSocket REQ, sync or COUNT frame, before admission.
pub(crate) fn record_ws_read(kind: &'static str) {
    metrics::counter!("buzz_ws_reads_total", "type" => kind).increment(1);
}

/// Record how one WebSocket read ended and how long it took. `outcome` is
/// `served`, `denied`, `error` or `aborted`; `reason` is the fixed denial or
/// error code, or `none`.
pub(crate) fn record_ws_read_finished(
    kind: &'static str,
    outcome: &'static str,
    reason: Option<&'static str>,
    seconds: f64,
) {
    metrics::histogram!(
        "buzz_ws_read_seconds",
        "type" => kind,
        "outcome" => outcome,
        "reason" => reason.unwrap_or("none"),
    )
    .record(seconds);
}

/// Export the partition audit counters at zero before the first audit, so
/// `increase()`-based alerts count the first failure and every new outcome.
pub(crate) fn initialize_partition_audit_metric_series() {
    buzz_db::partition::initialize_audit_metric_series();
    metrics::counter!("buzz_partition_audit_failures_total").increment(0);
}

const DEPRECATED_REQUESTS_METRIC: &str = "buzz_deprecated_requests_total";

/// An HTTP endpoint that `docs/deprecations.md` lists for removal.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DeprecatedEndpoint {
    /// `GET /api/admin/v1/probe`, replaced by NIP-SR.
    AdminProbe,
}

impl DeprecatedEndpoint {
    const ALL: [Self; 1] = [Self::AdminProbe];

    fn as_str(self) -> &'static str {
        match self {
            Self::AdminProbe => "admin_probe",
        }
    }
}

/// Count one request to an endpoint that is due for removal.
pub(crate) fn record_deprecated_request(endpoint: DeprecatedEndpoint) {
    add_deprecated_requests(endpoint, 1);
}

/// Export zeros at boot, so "no requests" differs from "not measured".
fn initialize_deprecated_request_series() {
    for endpoint in DeprecatedEndpoint::ALL {
        add_deprecated_requests(endpoint, 0);
    }
}

fn add_deprecated_requests(endpoint: DeprecatedEndpoint, count: u64) {
    metrics::counter!(DEPRECATED_REQUESTS_METRIC, "endpoint" => endpoint.as_str()).increment(count);
}

/// Record one issued NIP-42 challenge after it enters the connection writer.
///
/// Before this lifecycle contract, `buzz_auth_attempts_total` incremented only
/// when an AUTH frame reached the pending handler. It now uses one consistent,
/// recovery-oriented unit: challenges successfully queued to the connection.
pub(crate) fn record_auth_attempt_started() {
    metrics::counter!(
        "buzz_auth_attempts_total",
        "method" => AUTH_METHOD_NIP42
    )
    .increment(1);
}

/// Record exactly one bounded terminal for an authentication attempt.
pub(crate) fn record_auth_outcome(outcome: AuthOutcome, duration: Duration) {
    metrics::counter!(
        "buzz_auth_outcomes_total",
        "method" => AUTH_METHOD_NIP42,
        "outcome" => outcome.as_str()
    )
    .increment(1);
    metrics::histogram!(
        "buzz_auth_duration_seconds",
        "method" => AUTH_METHOD_NIP42,
        "outcome" => outcome.as_str()
    )
    .record(duration.as_secs_f64());
}

/// Record protocol noise after the issued challenge already terminalized.
pub(crate) fn record_post_terminal_auth_frame(state: AuthPostTerminalState) {
    metrics::counter!(
        "buzz_auth_post_terminal_frames_total",
        "state" => state.as_str()
    )
    .increment(1);
}

#[cfg(test)]
pub(crate) fn readiness_test_recorder() -> (
    metrics_exporter_prometheus::PrometheusRecorder,
    metrics_exporter_prometheus::PrometheusHandle,
) {
    readiness_test_recorder_with_idle_timeout(300)
}

#[cfg(test)]
pub(crate) fn readiness_test_recorder_with_idle_timeout(
    gauge_idle_timeout_secs: u64,
) -> (
    metrics_exporter_prometheus::PrometheusRecorder,
    metrics_exporter_prometheus::PrometheusHandle,
) {
    let recorder = configured_prometheus_builder(gauge_idle_timeout_secs)
        .expect("valid test metrics buckets")
        .build_recorder();
    let handle = recorder.handle();
    (recorder, handle)
}

/// Request-local event classification shared by the bridge and outer timer.
/// Unknown covers failures before parsing; invalid covers malformed event JSON.
#[derive(Clone, Default)]
pub struct EventMetricType(std::sync::Arc<std::sync::atomic::AtomicU64>);

impl EventMetricType {
    pub(crate) fn parsed(&self, kind: u32) {
        // Reserve 0 and 1 for pre-parse outcomes without colliding with event kinds.
        self.0
            .store(u64::from(kind) + 2, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn invalid(&self) {
        self.0.store(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn label(&self) -> String {
        use buzz_core::kind::*;

        let kind = match self.0.load(std::sync::atomic::Ordering::Relaxed) {
            0 => return "unknown".to_owned(),
            1 => return "invalid".to_owned(),
            encoded => (encoded - 2) as u32,
        };
        match kind {
            KIND_STREAM_MESSAGE
            | KIND_STREAM_MESSAGE_V2
            | KIND_TEXT_NOTE
            | KIND_FORUM_POST
            | KIND_FORUM_COMMENT => "message".to_owned(),
            KIND_PROFILE | KIND_AGENT_PROFILE => "profile_update".to_owned(),
            KIND_IA_ARCHIVE_REQUEST => "identity_archive".to_owned(),
            KIND_IA_UNARCHIVE_REQUEST => "identity_unarchive".to_owned(),
            KIND_REACTION => "reaction".to_owned(),
            KIND_TYPING_INDICATOR => "typing".to_owned(),
            _ => {
                let registered =
                    i32::try_from(kind).map_or_else(|_| "other".to_owned(), registered_kind_label);
                if registered == "other" {
                    registered
                } else {
                    format!("kind_{registered}")
                }
            }
        }
    }
}

/// Axum middleware that records CAKE framework HTTP metrics.
///
/// Emits:
/// - `http_requests_total{code, caller, action}` — counter
/// - `http_request_latency_ms{code, caller, action}` — histogram
///
/// Skips health/metrics paths (`/_*`, `/health`) to avoid polluting dashboards.
///
/// Labels:
/// - `code`: exact HTTP status code (e.g. "200", "404")
/// - `caller`: upstream service from Istio `x-envoy-downstream-service-cluster` header
/// - `action`: matched route pattern (e.g. `/api/channels/{channel_id}`)
/// - `event_type`: bounded event class on `/events` only; `unknown` before parsing
pub async fn track_metrics(mut req: Request, next: Next) -> Response {
    // Use the route pattern (e.g. "/api/channels/{channel_id}"), NOT the raw URI.
    // Falling back to raw URI on 404s would create unbounded cardinality from scanners.
    let path = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned());

    // Skip health probes, metrics endpoint, and unmatched paths (404 scanners).
    match path.as_deref() {
        Some(p) if p.starts_with("/_") || p == "/health" || p == "/metrics" => {
            return next.run(req).await;
        }
        None => {
            // No matched route — 404/scanner traffic. Skip to avoid cardinality bomb.
            return next.run(req).await;
        }
        _ => {}
    }
    let action = path.unwrap(); // safe: None case returned above

    // Caller from Istio header. In CAKE, this is set by the mesh (trusted).
    // On the public TCP listener it's client-controlled, so validate format:
    // only accept short alphanumeric-with-hyphens service names.
    let caller = req
        .headers()
        .get("x-envoy-downstream-service-cluster")
        .and_then(|v| v.to_str().ok())
        .filter(|s| {
            s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .unwrap_or("unknown")
        .to_owned();

    // Share classification without reading, buffering or re-parsing the body.
    // The bridge sets it only when its normal admission/parse path reaches it.
    let event_type = (action == "/events").then(EventMetricType::default);
    if let Some(event_type) = &event_type {
        req.extensions_mut().insert(event_type.clone());
    }
    let start = Instant::now();
    let response = next.run(req).await;
    let status = response.status().as_u16().to_string();
    let latency_ms = start.elapsed().as_secs_f64() * 1000.0;

    let mut labels = vec![("code", status), ("caller", caller), ("action", action)];
    if let Some(event_type) = event_type {
        labels.push(("event_type", event_type.label()));
    }
    metrics::counter!("http_requests_total", &labels).increment(1);
    metrics::histogram!("http_request_latency_ms", &labels).record(latency_ms);

    response
}
#[cfg(test)]
mod contract_tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    const OUTCOMES: [&str; 4] = ["success", "timeout", "error", "cancelled"];

    #[test]
    fn event_type_labels_are_bounded_and_request_local() {
        let classification = super::EventMetricType::default();
        assert_eq!(classification.label(), "unknown");
        for (kind, expected) in [
            (0, "profile_update"),
            (10100, "profile_update"),
            (1, "message"),
            (9, "message"),
            (40002, "message"),
            (45001, "message"),
            (45003, "message"),
            (9035, "identity_archive"),
            (9036, "identity_unarchive"),
            (7, "reaction"),
            (20002, "typing"),
            (3, "kind_3"),
            (30621, "kind_30621"),
            (30999, "other"),
            (u32::MAX - 1, "other"),
            (u32::MAX, "other"),
        ] {
            classification.parsed(kind);
            assert_eq!(classification.label(), expected);
        }
        for &kind in buzz_core::kind::ALL_KINDS {
            classification.parsed(kind);
            assert_ne!(classification.label(), "other", "registered kind {kind}");
        }
        classification.invalid();
        assert_eq!(classification.label(), "invalid");
        assert_eq!(super::EventMetricType::default().label(), "unknown");
    }

    #[tokio::test]
    async fn event_metrics_time_full_request_and_preserve_early_failures() {
        use axum::{body::Body, middleware, routing::post, Extension, Router};
        use tower::ServiceExt;
        let app =
            Router::new()
                .route(
                    "/events",
                    post(
                        |Extension(classification): Extension<super::EventMetricType>,
                         body: String| async move {
                            if body == "archive" {
                                classification.parsed(buzz_core::kind::KIND_IA_ARCHIVE_REQUEST);
                            } else if body == "registered" {
                                classification.parsed(buzz_core::kind::KIND_PROJECT);
                            } else if body == "unregistered" {
                                classification.parsed(30999);
                            } else {
                                classification.invalid();
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            axum::http::StatusCode::BAD_REQUEST
                        },
                    ),
                )
                .route("/query", post(|| async { axum::http::StatusCode::OK }))
                .layer(middleware::from_fn(
                    |req: axum::extract::Request, next: axum::middleware::Next| async move {
                        if req.headers().contains_key("x-refuse-admission") {
                            return axum::http::StatusCode::UNAUTHORIZED.into_response();
                        }
                        next.run(req).await
                    },
                ))
                .layer(middleware::from_fn(super::track_metrics));
        use axum::response::IntoResponse;
        let (recorder, handle) = super::readiness_test_recorder();
        for body in [
            "archive",
            "registered",
            "unregistered",
            "invalid",
            "auth-refused",
        ] {
            let mut request = axum::http::Request::builder().uri("/events").method("POST");
            if body == "auth-refused" {
                request = request.header("x-refuse-admission", "true");
            }
            let request = request.body(Body::from(body)).expect("request");
            let _guard = metrics::set_default_local_recorder(&recorder);
            let response = app.clone().oneshot(request).await.expect("response");
            assert_eq!(
                response.status(),
                if body == "auth-refused" {
                    axum::http::StatusCode::UNAUTHORIZED
                } else {
                    axum::http::StatusCode::BAD_REQUEST
                }
            );
        }
        let exported = handle.render();
        for label in [
            "identity_archive",
            "kind_30621",
            "other",
            "invalid",
            "unknown",
        ] {
            assert!(
                exported
                    .lines()
                    .any(|line| line.starts_with("http_requests_total{")
                        && line.contains(&format!("event_type=\"{label}\""))
                        && line.ends_with(" 1")),
                "{exported}"
            );
            assert!(
                exported
                    .lines()
                    .any(|line| line.starts_with("http_request_latency_ms_count{")
                        && line.contains(&format!("event_type=\"{label}\""))),
                "{exported}"
            );
        }
        for label in ["identity_archive", "kind_30621", "other", "invalid"] {
            let sum: f64 = sample_value(
                &exported,
                "http_request_latency_ms_sum{",
                &[("event_type", label)],
            )
            .parse()
            .expect("latency sample");
            assert!(sum >= 10.0, "the whole handler must be timed: {exported}");
        }
        let _guard = metrics::set_default_local_recorder(&recorder);
        app.oneshot(
            axum::http::Request::builder()
                .uri("/query")
                .method("POST")
                .body(Body::empty())
                .expect("query request"),
        )
        .await
        .expect("query response");
        let exported = handle.render();
        let query = exported
            .lines()
            .find(|line| {
                line.starts_with("http_requests_total{") && line.contains("action=\"/query\"")
            })
            .expect("non-event request counted");
        assert!(!query.contains("event_type="), "{query}");
    }

    #[test]
    fn redis_ping_probe_exports_bucketed_round_trips_and_failures() {
        let (recorder, handle) = super::readiness_test_recorder();
        metrics::with_local_recorder(&recorder, || {
            super::describe_redis_metrics();
            super::record_redis_ping(Some(Duration::from_millis(3)));
            super::record_redis_ping(None);
        });
        let scrape = handle.render();
        assert!(
            scrape.contains("buzz_redis_ping_seconds_bucket{le=\"0.005\"} 1"),
            "{scrape}"
        );
        assert!(
            scrape.contains("buzz_redis_ping_seconds_count 1"),
            "{scrape}"
        );
        assert!(
            scrape.contains("buzz_redis_ping_failures_total 1"),
            "{scrape}"
        );
    }

    /// `le` edges of every `<metric>_bucket` line in a scrape, in order.
    fn bucket_edges<'a>(scrape: &'a str, metric: &str) -> Vec<&'a str> {
        let prefix = format!("{metric}_bucket{{");
        scrape
            .lines()
            .filter(|line| line.starts_with(&prefix))
            .filter_map(|line| line.split("le=\"").nth(1)?.split_once('"'))
            .map(|(edge, _)| edge)
            .collect()
    }

    #[test]
    fn datastore_operation_duration_resolves_seconds_scale_waits() {
        let (recorder, handle) = super::readiness_test_recorder();
        metrics::with_local_recorder(&recorder, || {
            metrics::histogram!("buzz_db_operation_duration_seconds", "operation" => "probe")
                .record(2.5);
            metrics::histogram!("buzz_event_processing_seconds").record(2.5);
        });
        let scrape = handle.render();
        assert_eq!(
            bucket_edges(&scrape, "buzz_db_operation_duration_seconds"),
            [
                "0.001", "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5", "1", "2", "3",
                "5", "10", "20", "30", "+Inf",
            ],
            "{scrape}"
        );
        assert!(
            scrape.contains(
                "buzz_db_operation_duration_seconds_bucket{operation=\"probe\",le=\"2\"} 0"
            ),
            "{scrape}"
        );
        assert!(
            scrape.contains(
                "buzz_db_operation_duration_seconds_bucket{operation=\"probe\",le=\"3\"} 1"
            ),
            "{scrape}"
        );
        // Other `_seconds` histograms keep the shared buckets.
        assert_eq!(
            bucket_edges(&scrape, "buzz_event_processing_seconds"),
            ["0.001", "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5", "1", "5", "+Inf",],
            "{scrape}"
        );
    }

    /// The shared `_seconds` buckets end at 5 s, which would put every
    /// visibility sample from a 10-second refresh to a broken index in one
    /// bucket and leave the two-minute alert with nothing to read.
    #[test]
    fn search_visibility_resolves_seconds_to_minutes() {
        let (recorder, handle) = super::readiness_test_recorder();
        metrics::with_local_recorder(&recorder, || {
            metrics::histogram!(buzz_search::indexer::VISIBILITY_HISTOGRAM).record(100.0);
        });
        let scrape = handle.render();
        assert_eq!(
            bucket_edges(&scrape, buzz_search::indexer::VISIBILITY_HISTOGRAM),
            [
                "0.5", "1", "2", "5", "10", "15", "20", "30", "45", "60", "90", "120", "180",
                "240", "300", "600", "+Inf",
            ],
            "{scrape}"
        );
        assert!(
            scrape.contains("buzz_search_visibility_seconds_bucket{le=\"90\"} 0"),
            "{scrape}"
        );
        assert!(
            scrape.contains("buzz_search_visibility_seconds_bucket{le=\"120\"} 1"),
            "{scrape}"
        );
    }

    #[test]
    fn audit_log_batch_size_exports_explicit_histogram_buckets() {
        let (recorder, handle) = super::readiness_test_recorder();
        metrics::with_local_recorder(&recorder, || {
            metrics::histogram!("buzz_audit_log_batch_size").record(24.0);
        });
        let scrape = handle.render();
        assert_eq!(
            bucket_edges(&scrape, "buzz_audit_log_batch_size"),
            ["1", "2", "4", "8", "16", "32", "64", "128", "+Inf"],
            "{scrape}"
        );
        assert!(
            scrape.contains("buzz_audit_log_batch_size_bucket{le=\"16\"} 0"),
            "{scrape}"
        );
        assert!(
            scrape.contains("buzz_audit_log_batch_size_bucket{le=\"32\"} 1"),
            "{scrape}"
        );
        assert!(
            !scrape.contains("buzz_audit_log_batch_size{quantile="),
            "{scrape}"
        );
    }

    #[tokio::test]
    async fn redis_ping_probe_counts_an_unreachable_connection_as_a_failure() {
        let (recorder, handle) = super::readiness_test_recorder();
        let connection =
            buzz_pubsub::redis_connection("redis://127.0.0.1:1").expect("lazy connection");
        let _guard = metrics::set_default_local_recorder(&recorder);
        super::probe_redis_command_connection(&connection).await;
        let scrape = handle.render();
        assert!(
            scrape.contains("buzz_redis_ping_failures_total 1"),
            "{scrape}"
        );
        assert!(
            !scrape.contains("buzz_redis_ping_seconds_count"),
            "{scrape}"
        );
    }

    fn label_keys(line: &str) -> BTreeSet<&str> {
        line.split_once('{')
            .and_then(|(_, rest)| rest.split_once('}'))
            .map(|(labels, _)| {
                labels
                    .split(',')
                    .filter_map(|label| label.split_once('=').map(|(key, _)| key))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn sample_value<'a>(scrape: &'a str, metric: &str, labels: &[(&str, &str)]) -> &'a str {
        scrape
            .lines()
            .find(|line| {
                line.starts_with(metric)
                    && labels
                        .iter()
                        .all(|(key, value)| line.contains(&format!(r#"{key}="{value}""#)))
            })
            .and_then(|line| line.rsplit_once(' ').map(|(_, value)| value))
            .unwrap_or_else(|| panic!("missing {metric} with {labels:?} in scrape:\n{scrape}"))
    }

    #[test]
    fn production_pool_sampler_has_fixed_roles_utilization_and_compatibility_metrics() {
        let (recorder, handle) = super::readiness_test_recorder();
        metrics::with_local_recorder(&recorder, || {
            super::describe_db_pool_metrics();
            super::record_db_pool_metrics(super::DbPoolMetricsInput {
                writer: buzz_db::DbPoolStats {
                    size: 12,
                    idle: 5,
                    max: 20,
                },
                reader: None,
                audit: None,
                search: buzz_db::DbPoolStats {
                    size: 4,
                    idle: 1,
                    max: 10,
                },
                search_primary: None,
                search_indexer: None,
            });
        });

        let scrape = handle.render();
        let connections = scrape
            .lines()
            .filter(|line| line.starts_with("buzz_db_pool_connections{"))
            .collect::<Vec<_>>();
        let max_connections = scrape
            .lines()
            .filter(|line| line.starts_with("buzz_db_pool_max_connections{"))
            .collect::<Vec<_>>();
        let configured = scrape
            .lines()
            .filter(|line| line.starts_with("buzz_db_pool_configured{"))
            .collect::<Vec<_>>();
        assert_eq!(connections.len(), 12, "unexpected scrape:\n{scrape}");
        assert_eq!(max_connections.len(), 6, "unexpected scrape:\n{scrape}");
        assert_eq!(configured.len(), 6, "unexpected scrape:\n{scrape}");
        assert_eq!(
            connections.len() + max_connections.len() + configured.len(),
            24,
            "physical pool contract must stay fixed at 24 raw series:\n{scrape}"
        );

        let roles = connections
            .iter()
            .filter_map(|line| {
                [
                    "writer",
                    "reader",
                    "audit",
                    "search",
                    "search_primary",
                    "search_indexer",
                ]
                .into_iter()
                .find(|role| line.contains(&format!(r#"pool_role="{role}""#)))
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            roles,
            BTreeSet::from([
                "writer",
                "reader",
                "audit",
                "search",
                "search_primary",
                "search_indexer"
            ])
        );
        assert!(connections
            .iter()
            .all(|line| label_keys(line) == BTreeSet::from(["pool_role", "state"])));
        assert!(max_connections
            .iter()
            .all(|line| label_keys(line) == BTreeSet::from(["pool_role"])));
        assert!(connections.iter().all(|line| {
            line.contains(r#"state="idle""#) || line.contains(r#"state="active""#)
        }));
        assert!(!connections
            .iter()
            .any(|line| line.contains(r#"state="size""#) || line.contains(r#"state="max""#)));

        assert_eq!(
            sample_value(
                &scrape,
                "buzz_db_pool_connections{",
                &[("pool_role", "writer"), ("state", "active")]
            ),
            "7"
        );
        for state in ["idle", "active"] {
            assert_eq!(
                sample_value(
                    &scrape,
                    "buzz_db_pool_connections{",
                    &[("pool_role", "reader"), ("state", state)]
                ),
                "0"
            );
        }
        assert_eq!(
            sample_value(
                &scrape,
                "buzz_db_pool_max_connections{",
                &[("pool_role", "writer")]
            ),
            "20"
        );
        assert_eq!(
            sample_value(
                &scrape,
                "buzz_db_pool_max_connections{",
                &[("pool_role", "reader")]
            ),
            "0"
        );
        assert_eq!(
            sample_value(
                &scrape,
                "buzz_db_pool_configured{",
                &[("pool_role", "reader")]
            ),
            "0"
        );
        assert_eq!(sample_value(&scrape, "buzz_db_pool_size ", &[]), "12");
        assert_eq!(sample_value(&scrape, "buzz_db_pool_idle ", &[]), "5");
        assert_eq!(sample_value(&scrape, "buzz_db_pool_active ", &[]), "7");
        assert_eq!(sample_value(&scrape, "buzz_db_pool_max ", &[]), "20");
        assert!(!scrape.contains("buzz_db_read_pool_size"));
    }

    #[test]
    fn production_pool_sampler_reports_configured_reader_and_legacy_reader_family() {
        let (recorder, handle) = super::readiness_test_recorder();
        metrics::with_local_recorder(&recorder, || {
            super::record_db_pool_metrics(super::DbPoolMetricsInput {
                writer: buzz_db::DbPoolStats {
                    size: 1,
                    idle: 1,
                    max: 50,
                },
                reader: Some(buzz_db::DbPoolStats {
                    size: 9,
                    idle: 2,
                    max: 15,
                }),
                audit: None,
                search: buzz_db::DbPoolStats {
                    size: 1,
                    idle: 1,
                    max: 10,
                },
                search_primary: None,
                search_indexer: None,
            });
        });

        let scrape = handle.render();
        assert_eq!(
            sample_value(
                &scrape,
                "buzz_db_pool_configured{",
                &[("pool_role", "reader")]
            ),
            "1"
        );
        assert_eq!(sample_value(&scrape, "buzz_db_read_pool_size ", &[]), "9");
        assert_eq!(sample_value(&scrape, "buzz_db_read_pool_idle ", &[]), "2");
        assert_eq!(sample_value(&scrape, "buzz_db_read_pool_active ", &[]), "7");
        assert_eq!(sample_value(&scrape, "buzz_db_read_pool_max ", &[]), "15");
    }

    #[tokio::test]
    async fn production_pool_sampler_preserves_audit_and_search_pool_provenance() {
        let audit_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect_lazy("postgres://localhost/buzz")
            .expect("construct lazy audit pool");
        let search_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(10)
            .connect_lazy("postgres://localhost/buzz")
            .expect("construct lazy search pool");
        let (recorder, handle) = super::readiness_test_recorder();

        metrics::with_local_recorder(&recorder, || {
            super::record_db_pool_metrics(super::DbPoolMetricsInput {
                writer: buzz_db::DbPoolStats {
                    size: 1,
                    idle: 1,
                    max: 50,
                },
                reader: None,
                audit: Some(buzz_db::DbPoolStats::from_pool(&audit_pool)),
                search: buzz_db::DbPoolStats::from_pool(&search_pool),
                search_primary: Some(buzz_db::DbPoolStats {
                    size: 2,
                    idle: 1,
                    max: 2,
                }),
                search_indexer: Some(buzz_db::DbPoolStats {
                    size: 0,
                    idle: 0,
                    max: 6,
                }),
            });
        });

        let scrape = handle.render();
        assert_eq!(
            sample_value(
                &scrape,
                "buzz_db_pool_max_connections{",
                &[("pool_role", "audit")]
            ),
            "5"
        );
        assert_eq!(
            sample_value(
                &scrape,
                "buzz_db_pool_max_connections{",
                &[("pool_role", "search")]
            ),
            "10"
        );
        assert_eq!(
            sample_value(
                &scrape,
                "buzz_db_pool_max_connections{",
                &[("pool_role", "search_primary")]
            ),
            "2"
        );
        assert_eq!(
            sample_value(
                &scrape,
                "buzz_db_pool_max_connections{",
                &[("pool_role", "search_indexer")]
            ),
            "6"
        );
        assert_eq!(
            sample_value(
                &scrape,
                "buzz_db_pool_configured{",
                &[("pool_role", "search_indexer")]
            ),
            "1"
        );
    }

    #[test]
    fn production_builder_exports_frozen_db_pool_and_connection_contracts() {
        let (recorder, handle) = super::readiness_test_recorder();
        metrics::with_local_recorder(&recorder, || {
            super::describe_db_pool_metrics();
            for (pool_role, operation) in buzz_db::DB_POOL_ACQUIRE_VALID_PAIRS {
                metrics::counter!(
                    "buzz_db_pool_acquire_started_total",
                    "pool_role" => pool_role,
                    "operation" => operation,
                )
                .increment(1);
                metrics::histogram!(
                    "buzz_db_pool_acquire_duration_seconds",
                    "pool_role" => pool_role,
                    "operation" => operation,
                )
                .record(0.02);
                metrics::gauge!(
                    "buzz_db_pool_waiters",
                    "pool_role" => pool_role,
                    "operation" => operation,
                )
                .set(0.0);
                for outcome in OUTCOMES {
                    metrics::counter!(
                        "buzz_db_pool_acquire_attempts_total",
                        "pool_role" => pool_role,
                        "operation" => operation,
                        "outcome" => outcome,
                    )
                    .increment(1);
                }
            }
            for (pool_role, step) in buzz_db::DB_CONNECTION_STARTED_STEPS {
                metrics::counter!(
                    "buzz_db_connection_step_started_total",
                    "pool_role" => pool_role.as_str(),
                    "step" => step.as_str(),
                )
                .increment(1);
            }
            for (pool_role, step) in buzz_db::DB_CONNECTION_DURATION_STEPS {
                metrics::histogram!(
                    "buzz_db_connection_step_duration_seconds",
                    "pool_role" => pool_role.as_str(),
                    "step" => step.as_str(),
                )
                .record(0.02);
            }
            for (pool_role, step, outcome) in buzz_db::DB_CONNECTION_TERMINALS {
                metrics::counter!(
                    "buzz_db_connection_step_attempts_total",
                    "pool_role" => pool_role.as_str(),
                    "step" => step.as_str(),
                    "outcome" => outcome.as_str(),
                )
                .increment(1);
            }
        });

        let scrape = handle.render();
        assert!(scrape.contains("# TYPE buzz_db_pool_acquire_started_total counter"));
        assert!(scrape.contains("# TYPE buzz_db_pool_acquire_duration_seconds histogram"));
        assert!(scrape.contains("# TYPE buzz_db_pool_acquire_attempts_total counter"));
        assert!(scrape.contains("# TYPE buzz_db_pool_waiters gauge"));
        assert!(scrape.contains("# HELP buzz_db_pool_acquire_duration_seconds Database pool checkout duration by valid pool role and operation"));
        assert!(scrape.contains("# HELP buzz_db_pool_acquire_attempts_total Database pool checkout terminals by valid pool role, operation, and outcome"));
        assert!(scrape.contains("# HELP buzz_db_pool_waiters Current tracked-operation database pool checkout attempts in progress by valid pool role and operation"));
        assert!(scrape.contains("# TYPE buzz_db_connection_step_started_total counter"));
        assert!(scrape.contains("# TYPE buzz_db_connection_step_attempts_total counter"));
        assert!(scrape.contains("# TYPE buzz_db_connection_step_duration_seconds histogram"));
        assert_eq!(super::DB_POOL_ACQUIRE_DURATION_UNIT, metrics::Unit::Seconds);
        let readiness_buckets = scrape
            .lines()
            .filter(|line| {
                line.starts_with("buzz_db_pool_acquire_duration_seconds_bucket{")
                    && line.contains("pool_role=\"writer\"")
                    && line.contains("operation=\"readiness\"")
            })
            .map(|line| {
                line.split(",le=\"")
                    .nth(1)
                    .and_then(|rest| rest.split_once('"').map(|(bucket, _)| bucket))
                    .expect("duration bucket carries le label")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            readiness_buckets,
            ["0.001", "0.005", "0.01", "0.025", "0.05", "0.15", "0.5", "1", "3", "+Inf",],
            "duration bucket contract drifted:\n{scrape}"
        );

        let raw_series = scrape
            .lines()
            .filter(|line| {
                line.starts_with("buzz_db_pool_acquire_started_total")
                    || line.starts_with("buzz_db_pool_acquire_duration_seconds")
                    || line.starts_with("buzz_db_pool_acquire_attempts_total")
                    || line.starts_with("buzz_db_pool_waiters{")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            raw_series.len(),
            buzz_db::DB_POOL_ACQUIRE_RAW_SERIES_PER_POD,
            "unexpected raw scrape:\n{scrape}"
        );

        for line in raw_series {
            let keys = label_keys(line);
            if line.starts_with("buzz_db_pool_acquire_duration_seconds_bucket") {
                assert_eq!(keys, BTreeSet::from(["le", "operation", "pool_role"]));
            } else if line.starts_with("buzz_db_pool_acquire_duration_seconds")
                || line.starts_with("buzz_db_pool_acquire_started_total")
            {
                assert_eq!(keys, BTreeSet::from(["operation", "pool_role"]));
            } else if line.starts_with("buzz_db_pool_acquire_attempts_total") {
                assert_eq!(keys, BTreeSet::from(["operation", "outcome", "pool_role"]));
            } else {
                assert_eq!(keys, BTreeSet::from(["operation", "pool_role"]));
            }
            assert!(!line.contains("operation=\"other\""));
            assert!(!line.contains("result="));
        }

        let connection_series = scrape
            .lines()
            .filter(|line| {
                line.starts_with("buzz_db_connection_step_started_total")
                    || line.starts_with("buzz_db_connection_step_attempts_total")
                    || line.starts_with("buzz_db_connection_step_duration_seconds")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            connection_series.len(),
            buzz_db::DB_CONNECTION_RAW_SERIES_PER_POD,
            "unexpected DB connection scrape:\n{scrape}"
        );
        for line in connection_series {
            let keys = label_keys(line);
            if line.starts_with("buzz_db_connection_step_duration_seconds_bucket") {
                assert_eq!(keys, BTreeSet::from(["le", "pool_role", "step"]));
            } else if line.starts_with("buzz_db_connection_step_attempts_total") {
                assert_eq!(keys, BTreeSet::from(["outcome", "pool_role", "step"]));
            } else {
                assert_eq!(keys, BTreeSet::from(["pool_role", "step"]));
            }
            assert!(!line.contains("reason="));
            assert!(!line.contains("connection_ordinal="));
        }
    }

    #[test]
    fn ws_reads_count_by_type_from_zero() {
        let (recorder, handle) = super::readiness_test_recorder();
        metrics::with_local_recorder(&recorder, || {
            super::describe_ws_read_metrics();
            super::initialize_ws_read_metric_series();
            assert!(handle
                .render()
                .contains("buzz_ws_reads_total{type=\"count\"} 0"));
            super::record_ws_read("req");
            super::record_ws_read("req");
            super::record_ws_read("count");
        });
        let scrape = handle.render();
        assert!(
            scrape.contains("buzz_ws_reads_total{type=\"req\"} 2"),
            "{scrape}"
        );
        assert!(
            scrape.contains("buzz_ws_reads_total{type=\"count\"} 1"),
            "{scrape}"
        );
    }

    #[test]
    fn read_shape_takes_the_most_specific_tag_of_any_filter() {
        use super::ReadShape;
        let parsed = |json: serde_json::Value| -> Vec<nostr::Filter> {
            serde_json::from_value(json).expect("filters")
        };
        let cases = [
            (serde_json::json!([{"kinds": [1]}]), ReadShape::Other),
            (serde_json::json!([{"#h": ["c"]}]), ReadShape::Channel),
            (serde_json::json!([{"#a": ["x"]}]), ReadShape::EtagAtag),
            (
                serde_json::json!([{"#e": ["x"]}, {"#h": ["c"]}]),
                ReadShape::EtagAtag,
            ),
            (
                serde_json::json!([{"#d": ["x"], "#e": ["y"]}]),
                ReadShape::Dtag,
            ),
            (
                serde_json::json!([{"#h": ["c"]}, {"#d": ["x"], "#p": ["abababababababababababababababababababababababababababababababab"]}]),
                ReadShape::Mentions,
            ),
            // Tag names are case-sensitive: `#P` is not a mention read.
            (serde_json::json!([{"#P": ["x"]}]), ReadShape::Other),
            (serde_json::json!([]), ReadShape::Other),
        ];
        for (filters, shape) in cases {
            assert_eq!(
                ReadShape::of_raw(filters.as_array().unwrap()),
                shape,
                "{filters}"
            );
            assert_eq!(
                ReadShape::of_filters(&parsed(filters.clone())),
                shape,
                "{filters}"
            );
        }
        // A NIP-AR sync gets the shape its raw filter gets.
        let channel = uuid::Uuid::new_v4().to_string();
        for (sync, shape) in [
            (
                serde_json::json!({"artifact": "current", "#h": [channel]}),
                ReadShape::Channel,
            ),
            (
                serde_json::json!({"artifact": "current", "#h": [channel], "#d": ["x"], "#type": ["t"]}),
                ReadShape::Dtag,
            ),
        ] {
            let parsed = buzz_core::artifact_sync::parse_sync(&sync).expect("valid sync");
            assert_eq!(ReadShape::of_sync(&parsed), shape, "{sync}");
            assert_eq!(ReadShape::of_raw([&sync]), shape, "{sync}");
        }
        // Raw artifact reads carry keys `nostr::Filter` would reject.
        let artifact = serde_json::json!([{"artifact": "current", "#p": ["abababababababababababababababababababababababababababababababab"], "#1": ["x"]}]);
        assert_eq!(
            ReadShape::of_raw(artifact.as_array().unwrap()),
            ReadShape::Mentions
        );
    }

    #[test]
    fn read_counter_exports_every_fixed_series_at_zero() {
        let (recorder, handle) = super::readiness_test_recorder();
        metrics::with_local_recorder(&recorder, super::initialize_ws_read_metric_series);
        let zeros = handle
            .render()
            .lines()
            .filter(|line| line.starts_with("buzz_reads_total{") && line.ends_with(" 0"))
            .count();
        assert_eq!(zeros, 2 * 3 * 5);
        assert_eq!(
            [
                super::actor_type(Some(true)),
                super::actor_type(Some(false)),
                super::actor_type(None),
            ],
            super::ACTOR_TYPES
        );
    }

    #[test]
    fn production_builder_exports_bounded_auth_contract_and_stable_zeros() {
        let (recorder, handle) = super::readiness_test_recorder();
        metrics::with_local_recorder(&recorder, || {
            super::describe_auth_metrics();
            super::initialize_auth_metric_series();
        });

        let stable_zero_scrape = handle.render();
        assert!(stable_zero_scrape.contains("buzz_auth_attempts_total{method=\"nip42\"} 0"));
        assert!(stable_zero_scrape.contains("buzz_ws_authenticated_connections_active 0"));
        let zero_outcomes = stable_zero_scrape
            .lines()
            .filter(|line| line.starts_with("buzz_auth_outcomes_total{") && line.ends_with(" 0"))
            .collect::<Vec<_>>();
        assert_eq!(
            zero_outcomes.len(),
            super::AuthOutcome::ALL.len(),
            "every bounded outcome must exist before the first attempt:\n{stable_zero_scrape}"
        );
        let zero_duration_counts = stable_zero_scrape
            .lines()
            .filter(|line| {
                line.starts_with("buzz_auth_duration_seconds_count{") && line.ends_with(" 0")
            })
            .count();
        let zero_duration_sums = stable_zero_scrape
            .lines()
            .filter(|line| {
                line.starts_with("buzz_auth_duration_seconds_sum{") && line.ends_with(" 0")
            })
            .count();
        let zero_duration_buckets = stable_zero_scrape
            .lines()
            .filter(|line| {
                line.starts_with("buzz_auth_duration_seconds_bucket{") && line.ends_with(" 0")
            })
            .count();
        assert_eq!(zero_duration_counts, super::AuthOutcome::ALL.len());
        assert_eq!(zero_duration_sums, super::AuthOutcome::ALL.len());
        assert_eq!(
            zero_duration_buckets,
            super::AuthOutcome::ALL.len() * 11,
            "every fixed outcome must export all zero buckets before traffic:\n{stable_zero_scrape}"
        );

        metrics::with_local_recorder(&recorder, || {
            super::record_auth_attempt_started();
            for outcome in super::AuthOutcome::ALL {
                super::record_auth_outcome(outcome, Duration::from_millis(20));
            }
            for state in super::AuthPostTerminalState::ALL {
                super::record_post_terminal_auth_frame(state);
            }
            let active = metrics::gauge!("buzz_ws_authenticated_connections_active");
            active.increment(1.0);
            active.decrement(1.0);
        });

        let scrape = handle.render();
        assert!(scrape.contains("# TYPE buzz_auth_attempts_total counter"));
        assert!(scrape.contains("# TYPE buzz_auth_outcomes_total counter"));
        assert!(scrape.contains("# TYPE buzz_auth_duration_seconds histogram"));
        assert!(scrape.contains("# TYPE buzz_ws_authenticated_connections_active gauge"));

        let raw_series = scrape
            .lines()
            .filter(|line| {
                line.starts_with("buzz_auth_attempts_total{")
                    || line.starts_with("buzz_auth_outcomes_total{")
                    || line.starts_with("buzz_auth_duration_seconds")
                    || line.starts_with("buzz_auth_post_terminal_frames_total{")
                    || line.starts_with("buzz_ws_authenticated_connections_active ")
            })
            .collect::<Vec<_>>();
        // 1 challenge + one series per outcome + 2 post-terminal states + 1 active gauge +, for
        // each outcome, 11 histogram buckets (including +Inf), sum, and count.
        let n = super::AuthOutcome::ALL.len();
        assert_eq!(
            raw_series.len(),
            1 + n + 2 + 1 + n * 13,
            "unexpected raw scrape:\n{scrape}"
        );

        for line in raw_series {
            let keys = label_keys(line);
            if line.starts_with("buzz_auth_attempts_total{") {
                assert_eq!(keys, BTreeSet::from(["method"]));
            } else if line.starts_with("buzz_auth_outcomes_total{") {
                assert_eq!(keys, BTreeSet::from(["method", "outcome"]));
            } else if line.starts_with("buzz_auth_post_terminal_frames_total{") {
                assert_eq!(keys, BTreeSet::from(["state"]));
            } else if line.starts_with("buzz_auth_duration_seconds_bucket{") {
                assert_eq!(keys, BTreeSet::from(["le", "method", "outcome"]));
            } else if line.starts_with("buzz_auth_duration_seconds") {
                assert_eq!(keys, BTreeSet::from(["method", "outcome"]));
            } else {
                assert!(keys.is_empty(), "active gauge must not add labels: {line}");
            }
            assert!(!line.contains("pubkey="));
            assert!(!line.contains("community="));
            assert!(!line.contains("connection="));
            assert!(!line.contains("pod="));
            assert!(!line.contains("version="));
            assert!(!line.contains("error="));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn occupied_listener_is_classified_as_bind() {
        let listener = std::net::TcpListener::bind(("0.0.0.0", 0)).expect("bind occupied port");
        let port = listener.local_addr().expect("occupied address").port();
        let error = try_install(port, 300).expect_err("occupied listener must fail");
        assert_eq!(error.failure(), MetricsInstallFailure::Bind);
    }

    #[tokio::test]
    async fn recorder_conflict_is_typed_in_an_isolated_process() {
        const CHILD_ENV: &str = "BUZZ_TEST_METRICS_RECORDER_CONFLICT";
        if std::env::var_os(CHILD_ENV).is_some() {
            let recorder = configured_prometheus_builder(300)
                .expect("valid test metrics buckets")
                .build_recorder();
            metrics::set_global_recorder(recorder).expect("install first recorder");
            let error = try_install(0, 300).expect_err("second recorder must fail");
            assert_eq!(error.failure(), MetricsInstallFailure::RecorderConflict);
            return;
        }

        crate::test_support::run_exact_test_child(
            "metrics::tests::recorder_conflict_is_typed_in_an_isolated_process",
            CHILD_ENV,
        );
    }
}

/// Fixtures for the partition audit alerts in
/// `docs/partition-catalog-monitoring.md`: the production exporter configuration
/// and audit metric emission export the series those rules read.
#[cfg(test)]
mod partition_alert_tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    const RUNS: &str = "buzz_partition_audit_runs_total";
    const LAST_SUCCESS: &str = "buzz_partition_audit_last_success_timestamp_seconds";
    const MANAGED_TABLES: [&str; 1] = ["events"];

    /// Sample value by `table` label for every sample of `metric` in a scrape.
    /// Counters with several `outcome` labels keep the last sample per table.
    fn samples(scrape: &str, metric: &str) -> BTreeMap<String, f64> {
        scrape
            .lines()
            .filter_map(|line| line.strip_prefix(metric)?.strip_prefix('{'))
            .filter_map(|labels| {
                let (_, rest) = labels.split_once(r#"table=""#)?;
                let (table, rest) = rest.split_once('"')?;
                let (_, value) = rest.rsplit_once(' ')?;
                Some((table.to_string(), value.parse().expect("numeric sample")))
            })
            .collect()
    }

    fn tables(scrape: &str, metric: &str) -> Vec<String> {
        samples(scrape, metric).into_keys().collect()
    }

    fn managed_tables() -> Vec<String> {
        MANAGED_TABLES
            .iter()
            .map(|table| table.to_string())
            .collect()
    }

    fn unreachable_db() -> buzz_db::Db {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(200))
            .connect_lazy("postgres://127.0.0.1:1/buzz")
            .expect("lazy test pool");
        buzz_db::Db::from_pool(pool)
    }

    fn current_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime")
    }

    #[test]
    fn never_successful_audits_export_a_zero_success_timestamp() {
        let (recorder, handle) = super::readiness_test_recorder_with_idle_timeout(1);
        metrics::with_local_recorder(&recorder, || {
            current_thread_runtime().block_on(async {
                assert!(unreachable_db().audit_partitions(3).await.is_err());
            });
        });

        let scrape = handle.render();
        assert_eq!(tables(&scrape, RUNS), managed_tables(), "{scrape}");
        let zero = MANAGED_TABLES
            .iter()
            .map(|table| (table.to_string(), 0.0))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(samples(&scrape, LAST_SUCCESS), zero, "{scrape}");
    }

    #[test]
    fn audit_counters_export_zero_baselines_before_the_first_audit() {
        let (recorder, handle) = super::readiness_test_recorder_with_idle_timeout(1);
        metrics::with_local_recorder(&recorder, super::initialize_partition_audit_metric_series);

        let scrape = handle.render();
        let zero_runs = scrape
            .lines()
            .filter(|line| line.starts_with(&format!("{RUNS}{{")) && line.ends_with(" 0"))
            .count();
        assert_eq!(zero_runs, MANAGED_TABLES.len() * 3, "{scrape}");
        assert!(
            scrape
                .lines()
                .any(|line| line == "buzz_partition_audit_failures_total 0"),
            "{scrape}"
        );

        // A first failure then reads as an increase from the zero baseline.
        metrics::with_local_recorder(&recorder, || {
            current_thread_runtime().block_on(async {
                assert!(unreachable_db().audit_partitions(3).await.is_err());
            });
        });
        let scrape = handle.render();
        for table in MANAGED_TABLES {
            for (outcome, value) in [("ok", 0), ("degraded", 0), ("error", 1)] {
                let line = scrape
                    .lines()
                    .find(|line| {
                        line.starts_with(&format!("{RUNS}{{"))
                            && line.contains(&format!(r#"table="{table}""#))
                            && line.contains(&format!(r#"outcome="{outcome}""#))
                    })
                    .unwrap_or_else(|| panic!("{table}/{outcome} missing:\n{scrape}"));
                assert!(line.ends_with(&format!(" {value}")), "{line}");
            }
        }
    }

    mod postgres_tests {
        use super::*;

        #[test]
        #[ignore = "requires Postgres"]
        fn failed_audits_keep_the_last_success_past_the_idle_timeout() {
            let idle_timeout = Duration::from_secs(1);
            let (recorder, handle) =
                crate::metrics::readiness_test_recorder_with_idle_timeout(idle_timeout.as_secs());
            let runtime = current_thread_runtime();
            let (working, failing) = metrics::with_local_recorder(&recorder, || {
                runtime.block_on(async {
                    let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
                        .await
                        .expect("connect test database");
                    let working = buzz_db::Db::from_pool(pool);
                    working.audit_partitions(3).await.expect("successful audit");
                    (working, unreachable_db())
                })
            });

            let scrape = handle.render();
            let first = samples(&scrape, LAST_SUCCESS);
            assert_eq!(first.keys().cloned().collect::<Vec<_>>(), managed_tables());

            let audit = |db: &buzz_db::Db| {
                metrics::with_local_recorder(&recorder, || {
                    runtime.block_on(async { db.audit_partitions(3).await.is_ok() })
                })
            };
            // A failed audit never makes the last success look fresh, and
            // sustained failures keep it exported past the idle timeout, so its
            // age keeps rising instead of the series disappearing.
            assert!(!audit(&failing));
            assert_eq!(samples(&handle.render(), LAST_SUCCESS), first);
            std::thread::sleep(idle_timeout + Duration::from_millis(250));
            assert!(!audit(&failing));
            assert_eq!(samples(&handle.render(), LAST_SUCCESS), first);

            // When audits stop running altogether the timestamp is evicted,
            // but the run counters remain for the not-running rule.
            std::thread::sleep(idle_timeout + Duration::from_millis(250));
            let scrape = handle.render();
            assert!(tables(&scrape, LAST_SUCCESS).is_empty(), "{scrape}");
            assert_eq!(tables(&scrape, RUNS), managed_tables(), "{scrape}");

            // The next success exports a fresh timestamp again.
            assert!(audit(&working));
            assert_eq!(tables(&handle.render(), LAST_SUCCESS), managed_tables());
        }
    }
}
