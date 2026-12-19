//! Prometheus metrics for the `/buzz/v1` private accessory API.
//!
//! Every label is a bounded static enum value — never a community, pubkey,
//! channel, or raw URI. Request counters and latency are recorded by
//! [`track_requests`] on the three fixed `/buzz/v1` routes, including when
//! `BUZZ_V1_ENABLED=false` (so requests reaching a disabled pod are still
//! observable without changing its wire behavior).

use std::sync::Arc;
use std::time::Instant;

use axum::{
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::Response,
};

use crate::state::AppState;

/// Total HTTP requests to `/buzz/v1` endpoints, by `endpoint` and `status_class`.
pub(crate) const REQUESTS_TOTAL: &str = "buzz_v1_requests_total";
/// HTTP request duration for `/buzz/v1` endpoints in seconds, by `endpoint`.
pub(crate) const REQUEST_DURATION_SECONDS: &str = "buzz_v1_request_duration_seconds";
/// Per-intent mark outcomes on `POST /buzz/v1/me/read-state`, by `intent` and `outcome`.
pub(crate) const MARKS_TOTAL: &str = "buzz_v1_marks_total";
/// Completed `GET /buzz/v1/me/activity` reads, by `mode` (`fill`, `since`, `reset`).
pub(crate) const ACTIVITY_READS_TOTAL: &str = "buzz_v1_activity_reads_total";
/// `GET /buzz/v1/me/activity?since=...` reads that returned `reset=true`, by `reason`.
pub(crate) const ACTIVITY_SINCE_RESETS_TOTAL: &str = "buzz_v1_activity_since_resets_total";
/// `/buzz/v1` requests that could not be served (503 or flag off), by `endpoint` and `reason`.
pub(crate) const UNAVAILABLE_TOTAL: &str = "buzz_v1_unavailable_total";

/// Bounded `/buzz/v1` route label.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Endpoint {
    Activity,
    Mentions,
    ReadState,
}

impl Endpoint {
    pub(crate) const ALL: [Self; 3] = [Self::Activity, Self::Mentions, Self::ReadState];

    pub(crate) fn from_path(path: &str) -> Option<Self> {
        match path {
            "/buzz/v1/me/activity" => Some(Self::Activity),
            "/buzz/v1/me/mentions" => Some(Self::Mentions),
            "/buzz/v1/me/read-state" => Some(Self::ReadState),
            _ => None,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Activity => "activity",
            Self::Mentions => "mentions",
            Self::ReadState => "read_state",
        }
    }
}

/// Bounded HTTP status class label.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StatusClass {
    S2xx,
    S3xx,
    S4xx,
    S5xx,
    Other,
}

impl StatusClass {
    pub(crate) const INITIALIZED: [Self; 4] = [Self::S2xx, Self::S3xx, Self::S4xx, Self::S5xx];

    pub(crate) const fn from_status(status: StatusCode) -> Self {
        match status.as_u16() / 100 {
            2 => Self::S2xx,
            3 => Self::S3xx,
            4 => Self::S4xx,
            5 => Self::S5xx,
            _ => Self::Other,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::S2xx => "2xx",
            Self::S3xx => "3xx",
            Self::S4xx => "4xx",
            Self::S5xx => "5xx",
            Self::Other => "other",
        }
    }
}

/// Bounded intent type label for `POST /buzz/v1/me/read-state`.
///
/// Includes `carry_state` ahead of its handler implementation so dashboards and
/// forward-rollout traffic share one stable label set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MarkIntent {
    MarkThrough,
    MarkRead,
    MarkUnread,
    SetState,
    SetFollow,
    CarryUnread,
    CarryState,
    Unknown,
}

impl MarkIntent {
    pub(crate) const ALL: [Self; 8] = [
        Self::MarkThrough,
        Self::MarkRead,
        Self::MarkUnread,
        Self::SetState,
        Self::SetFollow,
        Self::CarryUnread,
        Self::CarryState,
        Self::Unknown,
    ];

    pub(crate) fn from_wire_type(raw: Option<&str>) -> Self {
        match raw {
            Some("mark_through") => Self::MarkThrough,
            Some("mark_read") => Self::MarkRead,
            Some("mark_unread") => Self::MarkUnread,
            Some("set_state") => Self::SetState,
            Some("set_follow") => Self::SetFollow,
            Some("carry_unread") => Self::CarryUnread,
            Some("carry_state") => Self::CarryState,
            _ => Self::Unknown,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::MarkThrough => "mark_through",
            Self::MarkRead => "mark_read",
            Self::MarkUnread => "mark_unread",
            Self::SetState => "set_state",
            Self::SetFollow => "set_follow",
            Self::CarryUnread => "carry_unread",
            Self::CarryState => "carry_state",
            Self::Unknown => "unknown",
        }
    }
}

/// Bounded per-intent outcome label for `POST /buzz/v1/me/read-state`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MarkOutcome {
    Applied,
    Blocked,
    Invalid,
    Unknown,
}

impl MarkOutcome {
    pub(crate) const ALL: [Self; 4] = [Self::Applied, Self::Blocked, Self::Invalid, Self::Unknown];

    pub(crate) fn from_wire_status(status: Option<&str>) -> Self {
        match status {
            Some("applied") => Self::Applied,
            Some("blocked") => Self::Blocked,
            Some("invalid") => Self::Invalid,
            _ => Self::Unknown,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Blocked => "blocked",
            Self::Invalid => "invalid",
            Self::Unknown => "unknown",
        }
    }
}

/// Bounded read mode label for `GET /buzz/v1/me/activity`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ActivityReadMode {
    Fill,
    Since,
    Reset,
}

impl ActivityReadMode {
    pub(crate) const ALL: [Self; 3] = [Self::Fill, Self::Since, Self::Reset];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Fill => "fill",
            Self::Since => "since",
            Self::Reset => "reset",
        }
    }
}

/// Bounded reason label for `GET /buzz/v1/me/activity?since=...` resets.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SinceResetReason {
    /// The database query returned `reset=true` (marker outside horizon, seq
    /// ahead of the account, or more than `MAX_SINCE_ROWS` changes/removals).
    Query,
    /// The serialized `since` response exceeded the response byte limit.
    Oversize,
}

impl SinceResetReason {
    pub(crate) const ALL: [Self; 2] = [Self::Query, Self::Oversize];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Oversize => "oversize",
        }
    }
}

/// Bounded reason label for `/buzz/v1` unavailability (503 or flag disabled).
///
/// Carried as an Axum response extension on 503 responses produced by
/// `buzz_v1` handlers so [`track_requests`] records the exact cause once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UnavailableReason {
    /// `BUZZ_V1_ENABLED=false` (routes are unmounted).
    Disabled,
    /// Database reported an undefined table (`42P01`) or column (`42703`).
    MigrationMissing,
    /// Request exceeded the handler deadline.
    Timeout,
    /// Other database or connection-pool error.
    DbError,
    /// Admission, NIP-FI, rate-limit, membership, or ban-check 503.
    AuthUnavailable,
    /// Membership recheck mismatch, serialization/size limit, or other 503.
    Other,
}

impl UnavailableReason {
    pub(crate) const ALL: [Self; 6] = [
        Self::Disabled,
        Self::MigrationMissing,
        Self::Timeout,
        Self::DbError,
        Self::AuthUnavailable,
        Self::Other,
    ];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::MigrationMissing => "migration_missing",
            Self::Timeout => "timeout",
            Self::DbError => "db_error",
            Self::AuthUnavailable => "auth_unavailable",
            Self::Other => "other",
        }
    }
}

/// Classify a `DbError::kind()` string as `MigrationMissing` when Postgres
/// reports an undefined table (`42P01`) or undefined column (`42703`), or
/// `DbError` otherwise.
pub(crate) fn classify_db_error_kind(kind: &str) -> UnavailableReason {
    match kind {
        "database:42P01" | "database:42703" => UnavailableReason::MigrationMissing,
        _ => UnavailableReason::DbError,
    }
}

/// Classify a [`buzz_db::DbError`] for [`UNAVAILABLE_TOTAL`].
pub(crate) fn classify_db_error(error: &buzz_db::DbError) -> UnavailableReason {
    classify_db_error_kind(&error.kind())
}

/// Register Prometheus descriptions for all `/buzz/v1` metrics.
pub(crate) fn describe_metrics() {
    metrics::describe_counter!(
        REQUESTS_TOTAL,
        "HTTP requests to /buzz/v1 endpoints by endpoint and HTTP status class"
    );
    metrics::describe_histogram!(
        REQUEST_DURATION_SECONDS,
        metrics::Unit::Seconds,
        "HTTP request duration for /buzz/v1 endpoints in seconds"
    );
    metrics::describe_counter!(
        MARKS_TOTAL,
        "Read-state intent outcomes on POST /buzz/v1/me/read-state by intent type and outcome"
    );
    metrics::describe_counter!(
        ACTIVITY_READS_TOTAL,
        "Completed GET /buzz/v1/me/activity reads by mode (fill, since, reset)"
    );
    metrics::describe_counter!(
        ACTIVITY_SINCE_RESETS_TOTAL,
        "GET /buzz/v1/me/activity since reads that returned reset=true by reason"
    );
    metrics::describe_counter!(
        UNAVAILABLE_TOTAL,
        "/buzz/v1 requests that could not be served (503 Service Unavailable or flag disabled) by endpoint and reason"
    );
}

/// Pre-register zero-valued series for all bounded `/buzz/v1` metrics at startup.
pub(crate) fn initialize_series() {
    for endpoint in Endpoint::ALL {
        for status_class in StatusClass::INITIALIZED {
            metrics::counter!(
                REQUESTS_TOTAL,
                "endpoint" => endpoint.as_str(),
                "status_class" => status_class.as_str(),
            )
            .increment(0);
        }
        let _ = metrics::histogram!(
            REQUEST_DURATION_SECONDS,
            "endpoint" => endpoint.as_str(),
        );
        for reason in UnavailableReason::ALL {
            metrics::counter!(
                UNAVAILABLE_TOTAL,
                "endpoint" => endpoint.as_str(),
                "reason" => reason.as_str(),
            )
            .increment(0);
        }
    }
    for intent in MarkIntent::ALL {
        for outcome in MarkOutcome::ALL {
            metrics::counter!(
                MARKS_TOTAL,
                "intent" => intent.as_str(),
                "outcome" => outcome.as_str(),
            )
            .increment(0);
        }
    }
    for mode in ActivityReadMode::ALL {
        metrics::counter!(
            ACTIVITY_READS_TOTAL,
            "mode" => mode.as_str(),
        )
        .increment(0);
    }
    for reason in SinceResetReason::ALL {
        metrics::counter!(
            ACTIVITY_SINCE_RESETS_TOTAL,
            "reason" => reason.as_str(),
        )
        .increment(0);
    }
}

/// Record one intent outcome on `POST /buzz/v1/me/read-state`.
pub(super) fn record_mark(intent: MarkIntent, outcome: MarkOutcome) {
    metrics::counter!(
        MARKS_TOTAL,
        "intent" => intent.as_str(),
        "outcome" => outcome.as_str(),
    )
    .increment(1);
}

/// Record one completed `GET /buzz/v1/me/activity` read (and its reset reason, if any).
pub(super) fn record_activity_read(mode: ActivityReadMode, reset_reason: Option<SinceResetReason>) {
    metrics::counter!(
        ACTIVITY_READS_TOTAL,
        "mode" => mode.as_str(),
    )
    .increment(1);
    if let Some(reason) = reset_reason {
        metrics::counter!(
            ACTIVITY_SINCE_RESETS_TOTAL,
            "reason" => reason.as_str(),
        )
        .increment(1);
    }
}

fn record_request(
    endpoint: Endpoint,
    status: StatusCode,
    elapsed_secs: f64,
    buzz_v1_enabled: bool,
    unavailable_reason: Option<UnavailableReason>,
) {
    let status_class = StatusClass::from_status(status);
    metrics::counter!(
        REQUESTS_TOTAL,
        "endpoint" => endpoint.as_str(),
        "status_class" => status_class.as_str(),
    )
    .increment(1);
    metrics::histogram!(
        REQUEST_DURATION_SECONDS,
        "endpoint" => endpoint.as_str(),
    )
    .record(elapsed_secs);

    if !buzz_v1_enabled {
        metrics::counter!(
            UNAVAILABLE_TOTAL,
            "endpoint" => endpoint.as_str(),
            "reason" => UnavailableReason::Disabled.as_str(),
        )
        .increment(1);
    } else if status == StatusCode::SERVICE_UNAVAILABLE {
        let reason = unavailable_reason.unwrap_or(UnavailableReason::AuthUnavailable);
        metrics::counter!(
            UNAVAILABLE_TOTAL,
            "endpoint" => endpoint.as_str(),
            "reason" => reason.as_str(),
        )
        .increment(1);
    }
}

/// Inner request-tracking implementation shared by [`track_requests`] and unit tests.
async fn track_requests_with_enabled(buzz_v1_enabled: bool, req: Request, next: Next) -> Response {
    let Some(endpoint) = Endpoint::from_path(req.uri().path()) else {
        return next.run(req).await;
    };
    let start = Instant::now();
    let response = next.run(req).await;
    let reason = response.extensions().get::<UnavailableReason>().copied();
    record_request(
        endpoint,
        response.status(),
        start.elapsed().as_secs_f64(),
        buzz_v1_enabled,
        reason,
    );
    response
}

/// Axum middleware recording `/buzz/v1` request counters, latency, and
/// unavailability reasons without adding overhead to non-`/buzz/v1` routes.
pub(crate) async fn track_requests(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    track_requests_with_enabled(state.config.buzz_v1_enabled, req, next).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, middleware, response::IntoResponse, routing::get, Router};
    use buzz_db::personal_read::{Follow, ReadIntent, ReadState, ReadTarget};
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};
    use tower::ServiceExt;
    use uuid::Uuid;

    type SnapshotEntries = Vec<(
        metrics_util::CompositeKey,
        Option<metrics::Unit>,
        Option<metrics::SharedString>,
        DebugValue,
    )>;

    fn counter_value(
        entries: &SnapshotEntries,
        name: &str,
        expected_labels: &[(&str, &str)],
    ) -> u64 {
        entries
            .iter()
            .find_map(|(key, _, _, value)| {
                if key.key().name() != name {
                    return None;
                }
                let labels: Vec<(&str, &str)> =
                    key.key().labels().map(|l| (l.key(), l.value())).collect();
                let matches = expected_labels.len() == labels.len()
                    && expected_labels.iter().all(|pair| labels.contains(pair));
                matches.then_some(match value {
                    DebugValue::Counter(v) => *v,
                    _ => 0,
                })
            })
            .unwrap_or(0)
    }

    fn histogram_count(
        entries: &SnapshotEntries,
        name: &str,
        expected_labels: &[(&str, &str)],
    ) -> usize {
        entries
            .iter()
            .find_map(|(key, _, _, value)| {
                if key.key().name() != name {
                    return None;
                }
                let labels: Vec<(&str, &str)> =
                    key.key().labels().map(|l| (l.key(), l.value())).collect();
                let matches = expected_labels.len() == labels.len()
                    && expected_labels.iter().all(|pair| labels.contains(pair));
                matches.then_some(match value {
                    DebugValue::Histogram(samples) => samples.len(),
                    _ => 0,
                })
            })
            .unwrap_or(0)
    }

    #[test]
    fn endpoint_classification_is_strictly_bounded() {
        assert_eq!(
            Endpoint::from_path("/buzz/v1/me/activity"),
            Some(Endpoint::Activity)
        );
        assert_eq!(
            Endpoint::from_path("/buzz/v1/me/mentions"),
            Some(Endpoint::Mentions)
        );
        assert_eq!(
            Endpoint::from_path("/buzz/v1/me/read-state"),
            Some(Endpoint::ReadState)
        );
        for other in [
            "/buzz/v1",
            "/buzz/v1/me/activity/",
            "/buzz/v1/me/unknown",
            "/buzz/v1/channel/1234",
            "/events",
            "/query",
            "/",
        ] {
            assert_eq!(Endpoint::from_path(other), None, "{other}");
        }
    }

    #[test]
    fn every_read_intent_variant_and_carry_state_map_to_known_labels() {
        let target = ReadTarget {
            channel_id: Uuid::nil(),
            root_id: None,
        };
        let samples = [
            ReadIntent::MarkThrough {
                target: target.clone(),
                message_id: "aa".repeat(32),
            },
            ReadIntent::MarkRead {
                target: target.clone(),
                message_id: "aa".repeat(32),
            },
            ReadIntent::MarkUnread {
                target: target.clone(),
                message_id: None,
            },
            ReadIntent::CarryUnread {
                target: target.clone(),
            },
            ReadIntent::SetState {
                target: target.clone(),
                state: ReadState::Muted,
            },
            ReadIntent::SetFollow {
                target,
                follow: Follow::Followed,
            },
        ];
        for intent in &samples {
            // Exhaustive match guarantees any newly added ReadIntent variant
            // must be accounted for here and in MarkIntent::from_wire_type.
            let expected = match intent {
                ReadIntent::MarkThrough { .. } => MarkIntent::MarkThrough,
                ReadIntent::MarkRead { .. } => MarkIntent::MarkRead,
                ReadIntent::MarkUnread { .. } => MarkIntent::MarkUnread,
                ReadIntent::CarryUnread { .. } => MarkIntent::CarryUnread,
                ReadIntent::SetState { .. } => MarkIntent::SetState,
                ReadIntent::SetFollow { .. } => MarkIntent::SetFollow,
            };
            let wire = serde_json::to_value(intent).unwrap();
            let parsed = MarkIntent::from_wire_type(wire.get("type").and_then(|v| v.as_str()));
            assert_eq!(parsed, expected);
            assert_ne!(parsed, MarkIntent::Unknown);
        }
        assert_eq!(
            MarkIntent::from_wire_type(Some("carry_state")),
            MarkIntent::CarryState
        );
        for arbitrary in [
            None,
            Some(""),
            Some("custom_client_op"),
            Some("channel:abc"),
        ] {
            assert_eq!(MarkIntent::from_wire_type(arbitrary), MarkIntent::Unknown);
        }
    }

    #[test]
    fn db_error_kind_distinguishes_missing_migrations_from_other_errors() {
        assert_eq!(
            classify_db_error_kind("database:42P01"),
            UnavailableReason::MigrationMissing
        );
        assert_eq!(
            classify_db_error_kind("database:42703"),
            UnavailableReason::MigrationMissing
        );
        for other in [
            "database:57014",
            "database:55P03",
            "database:40P01",
            "pool_timed_out",
            "io",
            "other",
        ] {
            assert_eq!(
                classify_db_error_kind(other),
                UnavailableReason::DbError,
                "{other}"
            );
        }
    }

    #[test]
    fn marks_and_reads_counters_increment_on_each_path() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            describe_metrics();
            initialize_series();

            for intent in MarkIntent::ALL {
                for outcome in MarkOutcome::ALL {
                    record_mark(intent, outcome);
                }
            }

            record_activity_read(ActivityReadMode::Fill, None);
            record_activity_read(ActivityReadMode::Since, None);
            record_activity_read(ActivityReadMode::Reset, Some(SinceResetReason::Query));
            record_activity_read(ActivityReadMode::Reset, Some(SinceResetReason::Oversize));
        });

        let entries = snapshotter.snapshot().into_vec();
        for intent in MarkIntent::ALL {
            for outcome in MarkOutcome::ALL {
                assert_eq!(
                    counter_value(
                        &entries,
                        MARKS_TOTAL,
                        &[("intent", intent.as_str()), ("outcome", outcome.as_str())],
                    ),
                    1,
                    "intent={} outcome={}",
                    intent.as_str(),
                    outcome.as_str()
                );
            }
        }
        assert_eq!(
            counter_value(&entries, ACTIVITY_READS_TOTAL, &[("mode", "fill")]),
            1
        );
        assert_eq!(
            counter_value(&entries, ACTIVITY_READS_TOTAL, &[("mode", "since")]),
            1
        );
        assert_eq!(
            counter_value(&entries, ACTIVITY_READS_TOTAL, &[("mode", "reset")]),
            2
        );
        assert_eq!(
            counter_value(
                &entries,
                ACTIVITY_SINCE_RESETS_TOTAL,
                &[("reason", "query")]
            ),
            1
        );
        assert_eq!(
            counter_value(
                &entries,
                ACTIVITY_SINCE_RESETS_TOTAL,
                &[("reason", "oversize")]
            ),
            1
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn request_recording_tracks_endpoints_status_classes_latency_and_503_reasons() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        // Bind directly to `track_requests_with_enabled` and `auth::Error::into_response`
        // (the production middleware and 503 response-extension seams).
        let app = Router::new()
            .route("/buzz/v1/me/activity", get(|| async { StatusCode::OK }))
            .route(
                "/buzz/v1/me/mentions",
                get(|| async {
                    super::super::auth::Error::unavailable_with(UnavailableReason::MigrationMissing)
                        .into_response()
                }),
            )
            .route(
                "/buzz/v1/me/read-state",
                get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
            )
            .route("/events", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn(|req: Request, next: Next| async move {
                let enabled = req.headers().get("x-test-disabled").is_none();
                track_requests_with_enabled(enabled, req, next).await
            }));

        // 1. 200 OK on /buzz/v1/me/activity
        let resp = app
            .clone()
            .oneshot(
                Request::get("/buzz/v1/me/activity")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 2. 503 MigrationMissing on /buzz/v1/me/mentions
        let resp = app
            .clone()
            .oneshot(
                Request::get("/buzz/v1/me/mentions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 3. 503 without handler extension (outer NIP-FI guard) on /buzz/v1/me/read-state
        let resp = app
            .clone()
            .oneshot(
                Request::get("/buzz/v1/me/read-state")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 4. Flag disabled on /buzz/v1/me/activity
        let resp = app
            .clone()
            .oneshot(
                Request::get("/buzz/v1/me/activity")
                    .header("x-test-disabled", "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 5. Unrelated path /events must not touch buzz_v1_* metrics
        let resp = app
            .clone()
            .oneshot(Request::get("/events").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let entries = snapshotter.snapshot().into_vec();
        assert_eq!(
            counter_value(
                &entries,
                REQUESTS_TOTAL,
                &[("endpoint", "activity"), ("status_class", "2xx")],
            ),
            2
        );
        assert_eq!(
            histogram_count(
                &entries,
                REQUEST_DURATION_SECONDS,
                &[("endpoint", "activity")],
            ),
            2
        );
        assert_eq!(
            counter_value(
                &entries,
                REQUESTS_TOTAL,
                &[("endpoint", "mentions"), ("status_class", "5xx")],
            ),
            1
        );
        assert_eq!(
            counter_value(
                &entries,
                UNAVAILABLE_TOTAL,
                &[("endpoint", "mentions"), ("reason", "migration_missing"),],
            ),
            1
        );
        assert_eq!(
            counter_value(
                &entries,
                UNAVAILABLE_TOTAL,
                &[("endpoint", "read_state"), ("reason", "auth_unavailable"),],
            ),
            1
        );
        assert_eq!(
            counter_value(
                &entries,
                UNAVAILABLE_TOTAL,
                &[("endpoint", "activity"), ("reason", "disabled")],
            ),
            1
        );
    }

    #[test]
    fn prometheus_scrape_exports_all_initialized_buzz_v1_series_and_buckets() {
        let (recorder, handle) = crate::metrics::readiness_test_recorder_with_idle_timeout(300);
        metrics::with_local_recorder(&recorder, || {
            describe_metrics();
            initialize_series();
            record_request(Endpoint::Activity, StatusCode::OK, 0.042, true, None);
        });
        let scrape = handle.render();
        for metric in [
            REQUESTS_TOTAL,
            REQUEST_DURATION_SECONDS,
            MARKS_TOTAL,
            ACTIVITY_READS_TOTAL,
            ACTIVITY_SINCE_RESETS_TOTAL,
            UNAVAILABLE_TOTAL,
        ] {
            assert!(
                scrape.contains(metric),
                "expected {metric} in Prometheus output:\n{scrape}"
            );
        }
        // Duration histogram has finite buckets past the 8-second handler deadline.
        assert!(
            scrape.contains(
                "buzz_v1_request_duration_seconds_bucket{endpoint=\"activity\",le=\"10\"}"
            ),
            "expected 10s bucket on {REQUEST_DURATION_SECONDS}:\n{scrape}"
        );
        // Carry-state label is pre-registered for dashboards ahead of handler support.
        assert!(
            scrape.contains("buzz_v1_marks_total{intent=\"carry_state\",outcome=\"applied\"} 0"),
            "expected carry_state series:\n{scrape}"
        );
    }
}
