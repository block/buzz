//! Parsers for the env vars the relay reads outside [`crate::config::Config`].
//!
//! Each takes the raw value (`None` when unset) so its default and parse rule
//! are pinned by the tests below.

/// `BUZZ_AUTO_MIGRATE`, `BUZZ_AUTOMATIC_BACKFILLS` and `BUZZ_EXAMPLE_BACKFILL`:
/// off unless set to a truthy word.
pub fn opt_in(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        )
    })
}

/// `BUZZ_GIT_CONFORMANCE_PROBE`: on unless exactly `false`.
pub fn git_conformance_probe(value: Option<&str>) -> bool {
    value.is_none_or(|v| v != "false")
}

/// `BUZZ_GIT_PROBE_WRITERS`.
pub fn git_probe_writers(value: Option<&str>) -> usize {
    value.and_then(|v| v.parse().ok()).unwrap_or(32)
}

/// `BUZZ_GIT_PROBE_ROUNDS`.
pub fn git_probe_rounds(value: Option<&str>) -> usize {
    value.and_then(|v| v.parse().ok()).unwrap_or(3)
}

/// `BUZZ_RECONCILE_CHANNELS`: on when set to anything.
pub fn reconcile_channels(value: Option<&str>) -> bool {
    value.is_some()
}

/// `BUZZ_REAPER_INTERVAL_SECS`.
pub fn reaper_interval_secs(value: Option<&str>) -> u64 {
    value.and_then(|v| v.parse().ok()).unwrap_or(60)
}

/// `SPROUT_REMINDER_SCHEDULER_INTERVAL_SECS`.
pub fn reminder_scheduler_interval_secs(value: Option<&str>) -> u64 {
    value.and_then(|v| v.parse().ok()).unwrap_or(10)
}

/// `SPROUT_REMINDER_SCHEDULER_BATCH_LIMIT`.
pub fn reminder_scheduler_batch_limit(value: Option<&str>) -> i64 {
    value.and_then(|v| v.parse().ok()).unwrap_or(100)
}

/// `BUZZ_COMMUNITY_REVALIDATE_INTERVAL_SECS`, clamped to 1..=300.
pub fn community_revalidate_interval_secs(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(30)
        .clamp(1, 300)
}

/// `BUZZ_POOL_METRICS_INTERVAL_SECS`, at least 1 because
/// `tokio::time::interval` panics on zero.
pub fn pool_metrics_interval_secs(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(10)
        .max(1)
}

/// `BUZZ_USAGE_METRICS_INTERVAL_SECS`, with a floor that prevents a busy loop.
pub fn usage_metrics_interval_secs(value: Option<&str>) -> u64 {
    value.and_then(|v| v.parse().ok()).unwrap_or(300).max(5)
}

/// `BUZZ_USAGE_METRICS_IDLE_TIMEOUT_SECS`: a gauge lifetime that always
/// outlives several usage-poller ticks.
pub fn usage_metrics_idle_timeout_secs(value: Option<&str>, interval_secs: u64) -> u64 {
    value
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(900)
        .max(interval_secs.saturating_mul(3))
}

/// `SPROUT_MAX_NOT_BEFORE_DELTA`: the reminder horizon, one year by default.
pub fn max_not_before_delta(value: Option<&str>) -> u64 {
    value.and_then(|v| v.parse().ok()).unwrap_or(31_536_000)
}

/// `OTEL_SERVICE_NAME`, when set and non-empty.
pub fn otel_service_name(value: Option<&str>) -> String {
    value
        .filter(|s| !s.is_empty())
        .unwrap_or("buzz-relay")
        .to_string()
}

/// `OTEL_EXPORTER_OTLP_ENDPOINT`: tracing export is on when set at all.
pub fn otlp_export_enabled(value: Option<&str>) -> bool {
    value.is_some()
}

/// `BUZZ_MESH_ADVERTISE_ADDR` then `POD_IP` with the bound port, when either
/// yields an address.
pub fn mesh_advertise_addr(
    advertise: Option<&str>,
    pod_ip: Option<&str>,
    bound_port: u16,
) -> Option<String> {
    if let Some(addr) = advertise.map(str::trim).filter(|a| !a.is_empty()) {
        return Some(addr.to_string());
    }
    pod_ip
        .map(str::trim)
        .filter(|ip| !ip.is_empty() && bound_port != 0)
        .map(|ip| format!("{ip}:{bound_port}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_env_pins_defaults_and_parse_rules() {
        for (value, expected) in [
            (None, false),
            (Some(" YES "), true),
            (Some("on"), true),
            (Some("1"), true),
            (Some("false"), false),
            (Some("junk"), false),
        ] {
            assert_eq!(opt_in(value), expected, "{value:?}");
        }
        for (value, expected) in [
            (None, true),
            (Some("false"), false),
            (Some("FALSE"), true),
            (Some("0"), true),
        ] {
            assert_eq!(git_conformance_probe(value), expected, "{value:?}");
        }
        assert_eq!(git_probe_writers(None), 32);
        assert_eq!(git_probe_writers(Some("7")), 7);
        assert_eq!(git_probe_writers(Some(" 7")), 32);
        assert_eq!(git_probe_rounds(None), 3);
        assert_eq!(git_probe_rounds(Some("9")), 9);
        assert_eq!(git_probe_rounds(Some("x")), 3);
        assert!(!reconcile_channels(None));
        assert!(reconcile_channels(Some("")));
        assert_eq!(reaper_interval_secs(None), 60);
        assert_eq!(reaper_interval_secs(Some("5")), 5);
        assert_eq!(reaper_interval_secs(Some("-5")), 60);
        assert_eq!(reminder_scheduler_interval_secs(None), 10);
        assert_eq!(reminder_scheduler_interval_secs(Some("2")), 2);
        assert_eq!(reminder_scheduler_batch_limit(None), 100);
        assert_eq!(reminder_scheduler_batch_limit(Some("-1")), -1);
        assert_eq!(community_revalidate_interval_secs(None), 30);
        assert_eq!(community_revalidate_interval_secs(Some("0")), 1);
        assert_eq!(community_revalidate_interval_secs(Some("999")), 300);
        assert_eq!(pool_metrics_interval_secs(None), 10);
        assert_eq!(pool_metrics_interval_secs(Some("0")), 1);
        assert_eq!(usage_metrics_interval_secs(None), 300);
        assert_eq!(usage_metrics_interval_secs(Some("1")), 5);
        assert_eq!(usage_metrics_interval_secs(Some("60")), 60);
        assert_eq!(usage_metrics_idle_timeout_secs(None, 300), 900);
        assert_eq!(usage_metrics_idle_timeout_secs(None, 400), 1200);
        assert_eq!(usage_metrics_idle_timeout_secs(Some("2000"), 300), 2000);
        assert_eq!(usage_metrics_idle_timeout_secs(Some("x"), 300), 900);
        assert_eq!(max_not_before_delta(None), 31_536_000);
        assert_eq!(max_not_before_delta(Some("60")), 60);
        assert_eq!(max_not_before_delta(Some("-1")), 31_536_000);
        assert_eq!(otel_service_name(None), "buzz-relay");
        assert_eq!(otel_service_name(Some("")), "buzz-relay");
        assert_eq!(otel_service_name(Some("relay-x")), "relay-x");
        assert!(!otlp_export_enabled(None));
        assert!(otlp_export_enabled(Some("")));
        assert_eq!(
            mesh_advertise_addr(Some(" 10.0.0.1:1 "), Some("10.0.0.2"), 9),
            Some("10.0.0.1:1".into())
        );
        assert_eq!(
            mesh_advertise_addr(Some(" "), Some("10.0.0.2"), 9),
            Some("10.0.0.2:9".into())
        );
        assert_eq!(mesh_advertise_addr(None, Some("10.0.0.2"), 0), None);
        assert_eq!(mesh_advertise_addr(None, Some(" "), 9), None);
        assert_eq!(mesh_advertise_addr(None, None, 9), None);
    }
}
