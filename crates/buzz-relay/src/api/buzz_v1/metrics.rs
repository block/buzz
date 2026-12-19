//! Prometheus metrics for the `/buzz/v1` private accessory API.
//!
//! Every label is a bounded static string — never a community, pubkey, channel,
//! or raw URI. Request counters and latency are recorded inside
//! [`crate::metrics::track_metrics`] for the three fixed `/buzz/v1` routes,
//! including when `BUZZ_V1_ENABLED=false` (so requests reaching a disabled pod
//! remain observable without changing its 404 wire behavior).

use axum::{http::StatusCode, response::Response};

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
/// `/buzz/v1` requests that could not be served (503 or flag disabled), by `endpoint` and `reason`.
pub(crate) const UNAVAILABLE_TOTAL: &str = "buzz_v1_unavailable_total";

const ENDPOINTS: [&str; 3] = ["activity", "mentions", "read_state"];
const STATUS_CLASSES: [&str; 3] = ["2xx", "4xx", "5xx"];
const KNOWN_MARK_INTENTS: [&str; 7] = [
    "mark_through",
    "mark_read",
    "mark_unread",
    "set_state",
    "set_follow",
    "carry_unread",
    "carry_state",
];
const MARK_OUTCOMES: [&str; 4] = ["applied", "blocked", "invalid", "unknown"];
const ACTIVITY_READ_MODES: [&str; 3] = ["fill", "since", "reset"];
const SINCE_RESET_REASONS: [&str; 2] = ["query", "oversize"];

/// Bounded reason label for `/buzz/v1` unavailability (503 or flag disabled).
///
/// Carried as an Axum response extension on 503 responses produced by
/// `buzz_v1` handlers so [`record_response`] records the exact cause once.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UnavailableReason {
    Disabled,
    MigrationMissing,
    Timeout,
    DbError,
    AuthUnavailable,
    Other,
}

impl UnavailableReason {
    const ALL: [Self; 6] = [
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

/// Map an exact `/buzz/v1` request path to its bounded `endpoint` label.
pub(crate) fn endpoint_from_path(path: &str) -> Option<&'static str> {
    match path {
        "/buzz/v1/me/activity" => Some("activity"),
        "/buzz/v1/me/mentions" => Some("mentions"),
        "/buzz/v1/me/read-state" => Some("read_state"),
        _ => None,
    }
}

const fn status_class(status: StatusCode) -> &'static str {
    match status.as_u16() / 100 {
        2 => "2xx",
        3 => "3xx",
        4 => "4xx",
        5 => "5xx",
        _ => "other",
    }
}

/// Map a raw `POST /buzz/v1/me/read-state` intent `type` to its bounded label.
///
/// Includes `carry_state` ahead of its handler implementation so dashboards and
/// forward-rollout traffic share one stable label set.
pub(super) fn mark_intent_label(raw: Option<&str>) -> &'static str {
    match raw {
        Some("mark_through") => "mark_through",
        Some("mark_read") => "mark_read",
        Some("mark_unread") => "mark_unread",
        Some("set_state") => "set_state",
        Some("set_follow") => "set_follow",
        Some("carry_unread") => "carry_unread",
        Some("carry_state") => "carry_state",
        _ => "unknown",
    }
}

/// Map a per-intent wire `status` to its bounded outcome label.
pub(super) fn mark_outcome_label(status: Option<&str>) -> &'static str {
    match status {
        Some("applied") => "applied",
        Some("blocked") => "blocked",
        Some("invalid") => "invalid",
        _ => "unknown",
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

/// Pre-register zero-valued series for reachable bounded `/buzz/v1` metrics at startup.
pub(crate) fn initialize_series() {
    for endpoint in ENDPOINTS {
        for class in STATUS_CLASSES {
            metrics::counter!(REQUESTS_TOTAL, "endpoint" => endpoint, "status_class" => class)
                .increment(0);
        }
        let _ = metrics::histogram!(REQUEST_DURATION_SECONDS, "endpoint" => endpoint);
        for reason in UnavailableReason::ALL {
            metrics::counter!(UNAVAILABLE_TOTAL, "endpoint" => endpoint, "reason" => reason.as_str())
                .increment(0);
        }
    }
    for intent in KNOWN_MARK_INTENTS {
        for outcome in MARK_OUTCOMES {
            metrics::counter!(MARKS_TOTAL, "intent" => intent, "outcome" => outcome).increment(0);
        }
    }
    // Unknown wire intent types fail deserialization before dispatch and can only emit `invalid`.
    metrics::counter!(MARKS_TOTAL, "intent" => "unknown", "outcome" => "invalid").increment(0);
    for mode in ACTIVITY_READ_MODES {
        metrics::counter!(ACTIVITY_READS_TOTAL, "mode" => mode).increment(0);
    }
    for reason in SINCE_RESET_REASONS {
        metrics::counter!(ACTIVITY_SINCE_RESETS_TOTAL, "reason" => reason).increment(0);
    }
}

/// Record one intent outcome on `POST /buzz/v1/me/read-state`.
pub(super) fn record_mark(intent: &'static str, outcome: &'static str) {
    metrics::counter!(MARKS_TOTAL, "intent" => intent, "outcome" => outcome).increment(1);
}

/// Record one completed `GET /buzz/v1/me/activity` read (and its reset reason, if any).
pub(super) fn record_activity_read(mode: &'static str, reset_reason: Option<&'static str>) {
    metrics::counter!(ACTIVITY_READS_TOTAL, "mode" => mode).increment(1);
    if let Some(reason) = reset_reason {
        metrics::counter!(ACTIVITY_SINCE_RESETS_TOTAL, "reason" => reason).increment(1);
    }
}

/// Record request count, latency, and unavailability cause for one `/buzz/v1` response.
pub(crate) fn record_response(
    endpoint: &'static str,
    response: &Response,
    elapsed_secs: f64,
    buzz_v1_enabled: bool,
) {
    let status = response.status();
    let unavailable_reason = response.extensions().get::<UnavailableReason>().copied();
    metrics::counter!(
        REQUESTS_TOTAL,
        "endpoint" => endpoint,
        "status_class" => status_class(status),
    )
    .increment(1);
    metrics::histogram!(REQUEST_DURATION_SECONDS, "endpoint" => endpoint).record(elapsed_secs);

    // Classify 503 before disabled so admission/auth outages on a disabled pod
    // surface as `auth_unavailable` rather than being masked as `disabled`.
    if status == StatusCode::SERVICE_UNAVAILABLE {
        let reason = unavailable_reason.unwrap_or(UnavailableReason::AuthUnavailable);
        metrics::counter!(UNAVAILABLE_TOTAL, "endpoint" => endpoint, "reason" => reason.as_str())
            .increment(1);
    } else if !buzz_v1_enabled && status == StatusCode::NOT_FOUND {
        metrics::counter!(
            UNAVAILABLE_TOTAL,
            "endpoint" => endpoint,
            "reason" => UnavailableReason::Disabled.as_str(),
        )
        .increment(1);
    }
}

#[cfg(test)]
pub(super) mod test_support {
    use metrics_util::debugging::DebugValue;

    pub(in crate::api::buzz_v1) type SnapshotEntries = Vec<(
        metrics_util::CompositeKey,
        Option<metrics::Unit>,
        Option<metrics::SharedString>,
        DebugValue,
    )>;

    fn find_entry<'a>(
        entries: &'a SnapshotEntries,
        name: &str,
        expected: &[(&str, &str)],
    ) -> Option<&'a DebugValue> {
        entries.iter().find_map(|(key, _, _, value)| {
            if key.key().name() != name {
                return None;
            }
            let labels: Vec<_> = key.key().labels().map(|l| (l.key(), l.value())).collect();
            (expected.len() == labels.len() && expected.iter().all(|pair| labels.contains(pair)))
                .then_some(value)
        })
    }

    pub(in crate::api::buzz_v1) fn counter_value(
        entries: &SnapshotEntries,
        name: &str,
        expected: &[(&str, &str)],
    ) -> u64 {
        match find_entry(entries, name, expected) {
            Some(DebugValue::Counter(v)) => *v,
            _ => 0,
        }
    }

    pub(in crate::api::buzz_v1) fn histogram_count(
        entries: &SnapshotEntries,
        name: &str,
        expected: &[(&str, &str)],
    ) -> usize {
        match find_entry(entries, name, expected) {
            Some(DebugValue::Histogram(samples)) => samples.len(),
            _ => 0,
        }
    }

    pub(in crate::api::buzz_v1) fn buzz_v1_keys(entries: &SnapshotEntries) -> Vec<String> {
        let mut keys: Vec<String> = entries
            .iter()
            .filter(|(key, _, _, _)| key.key().name().starts_with("buzz_v1_"))
            .map(|(key, _, _, _)| {
                let mut labels: Vec<_> = key
                    .key()
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                labels.sort();
                format!("{}[{}]", key.key().name(), labels.join(","))
            })
            .collect();
        keys.sort();
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::*, *};
    use axum::{
        body::Body, extract::Request, middleware, response::IntoResponse, routing::get, Router,
    };
    use buzz_db::personal_read::{Follow, ReadIntent, ReadState, ReadTarget};
    use metrics_util::debugging::DebuggingRecorder;
    use tower::ServiceExt;
    use uuid::Uuid;

    #[test]
    fn label_classifiers_are_strictly_bounded() {
        for (path, expected) in [
            ("/buzz/v1/me/activity", Some("activity")),
            ("/buzz/v1/me/mentions", Some("mentions")),
            ("/buzz/v1/me/read-state", Some("read_state")),
            ("/buzz/v1", None),
            ("/buzz/v1/me/activity/", None),
            ("/buzz/v1/me/unknown", None),
            ("/events", None),
            ("/", None),
        ] {
            assert_eq!(endpoint_from_path(path), expected, "{path}");
        }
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
            // Exhaustive match guarantees any newly added ReadIntent variant is handled.
            let expected = match intent {
                ReadIntent::MarkThrough { .. } => "mark_through",
                ReadIntent::MarkRead { .. } => "mark_read",
                ReadIntent::MarkUnread { .. } => "mark_unread",
                ReadIntent::CarryUnread { .. } => "carry_unread",
                ReadIntent::SetState { .. } => "set_state",
                ReadIntent::SetFollow { .. } => "set_follow",
            };
            let wire = serde_json::to_value(intent).unwrap();
            assert_eq!(
                mark_intent_label(wire.get("type").and_then(|v| v.as_str())),
                expected
            );
        }
        assert_eq!(mark_intent_label(Some("carry_state")), "carry_state");
        for arbitrary in [
            None,
            Some(""),
            Some("custom_client_op"),
            Some("channel:abc"),
        ] {
            assert_eq!(mark_intent_label(arbitrary), "unknown");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn track_metrics_records_v1_paths_503_precedence_and_ignores_other_routes() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let enabled_app = Router::new()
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
            .route("/health", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn_with_state(
                true,
                crate::metrics::track_metrics,
            ));

        // Disabled router leaves `/buzz/v1/*` unmounted (404) and optionally simulates an inner guard.
        let disabled_app = Router::new()
            .route("/events", get(|| async { StatusCode::OK }))
            .layer(middleware::from_fn(
                |req: Request, next: middleware::Next| async move {
                    match req.headers().get("x-guard").and_then(|v| v.to_str().ok()) {
                        Some("503") => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        Some("401") => StatusCode::UNAUTHORIZED.into_response(),
                        _ => next.run(req).await,
                    }
                },
            ))
            .layer(middleware::from_fn_with_state(
                false,
                crate::metrics::track_metrics,
            ));

        use StatusCode as S;
        for (app, path, guard, want) in [
            (&enabled_app, "/buzz/v1/me/activity", None, S::OK),
            (
                &enabled_app,
                "/buzz/v1/me/mentions",
                None,
                S::SERVICE_UNAVAILABLE,
            ),
            (
                &enabled_app,
                "/buzz/v1/me/read-state",
                None,
                S::SERVICE_UNAVAILABLE,
            ),
            (&enabled_app, "/events", None, S::OK),
            (&enabled_app, "/health", None, S::OK),
            (&enabled_app, "/buzz/v1/me/unknown", None, S::NOT_FOUND),
            (&disabled_app, "/buzz/v1/me/activity", None, S::NOT_FOUND),
            (
                &disabled_app,
                "/buzz/v1/me/activity",
                Some("503"),
                S::SERVICE_UNAVAILABLE,
            ),
            (
                &disabled_app,
                "/buzz/v1/me/activity",
                Some("401"),
                S::UNAUTHORIZED,
            ),
        ] {
            let mut req = Request::get(path);
            if let Some(value) = guard {
                req = req.header("x-guard", value);
            }
            let resp = app
                .clone()
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), want, "{path} ({guard:?})");
        }

        let entries = snapshotter.snapshot().into_vec();
        for (ep, class, n) in [
            ("activity", "2xx", 1),
            ("activity", "4xx", 2),
            ("activity", "5xx", 1),
            ("mentions", "5xx", 1),
            ("read_state", "5xx", 1),
        ] {
            assert_eq!(
                counter_value(
                    &entries,
                    REQUESTS_TOTAL,
                    &[("endpoint", ep), ("status_class", class)]
                ),
                n,
                "requests {ep}/{class}"
            );
        }
        for (ep, reason, n) in [
            ("activity", "disabled", 1),
            ("activity", "auth_unavailable", 1),
            ("mentions", "migration_missing", 1),
            ("read_state", "auth_unavailable", 1),
        ] {
            assert_eq!(
                counter_value(
                    &entries,
                    UNAVAILABLE_TOTAL,
                    &[("endpoint", ep), ("reason", reason)]
                ),
                n,
                "unavailable {ep}/{reason}"
            );
        }
        assert_eq!(
            histogram_count(
                &entries,
                REQUEST_DURATION_SECONDS,
                &[("endpoint", "activity")]
            ),
            4
        );
        assert_eq!(
            buzz_v1_keys(&entries),
            vec![
                "buzz_v1_request_duration_seconds[endpoint=activity]",
                "buzz_v1_request_duration_seconds[endpoint=mentions]",
                "buzz_v1_request_duration_seconds[endpoint=read_state]",
                "buzz_v1_requests_total[endpoint=activity,status_class=2xx]",
                "buzz_v1_requests_total[endpoint=activity,status_class=4xx]",
                "buzz_v1_requests_total[endpoint=activity,status_class=5xx]",
                "buzz_v1_requests_total[endpoint=mentions,status_class=5xx]",
                "buzz_v1_requests_total[endpoint=read_state,status_class=5xx]",
                "buzz_v1_unavailable_total[endpoint=activity,reason=auth_unavailable]",
                "buzz_v1_unavailable_total[endpoint=activity,reason=disabled]",
                "buzz_v1_unavailable_total[endpoint=mentions,reason=migration_missing]",
                "buzz_v1_unavailable_total[endpoint=read_state,reason=auth_unavailable]",
            ]
        );
    }

    #[test]
    fn prometheus_scrape_exports_all_initialized_buzz_v1_series_and_buckets() {
        let (recorder, handle) = crate::metrics::readiness_test_recorder_with_idle_timeout(300);
        metrics::with_local_recorder(&recorder, || {
            describe_metrics();
            initialize_series();
            let ok = StatusCode::OK.into_response();
            record_response("activity", &ok, 0.042, true);
        });
        let scrape = handle.render();
        for required in [
            REQUESTS_TOTAL,
            REQUEST_DURATION_SECONDS,
            MARKS_TOTAL,
            ACTIVITY_READS_TOTAL,
            ACTIVITY_SINCE_RESETS_TOTAL,
            UNAVAILABLE_TOTAL,
            "buzz_v1_request_duration_seconds_bucket{endpoint=\"activity\",le=\"10\"}",
            "buzz_v1_marks_total{intent=\"carry_state\",outcome=\"applied\"} 0",
            "buzz_v1_marks_total{intent=\"unknown\",outcome=\"invalid\"} 0",
        ] {
            assert!(scrape.contains(required), "missing {required}:\n{scrape}");
        }
        for impossible in [
            "status_class=\"3xx\"",
            "buzz_v1_marks_total{intent=\"unknown\",outcome=\"applied\"}",
            "buzz_v1_marks_total{intent=\"unknown\",outcome=\"blocked\"}",
            "buzz_v1_marks_total{intent=\"unknown\",outcome=\"unknown\"}",
        ] {
            assert!(
                !scrape.contains(impossible),
                "unexpected {impossible}:\n{scrape}"
            );
        }
    }
}
