//! Cron expressions with an optional time zone, and when they next fire.
//!
//! `CRON_TZ=America/New_York 0 9 * * *` is read in that zone. Without the
//! prefix an expression is read in UTC.
//!
//! The zone is part of the expression, not a field beside it, because relays
//! that predate it reject the whole expression. An unknown field they would
//! ignore, and fire the same schedule at the UTC time.

use chrono::{DateTime, Duration, Utc};
use jiff::tz::{AmbiguousOffset, Offset, TimeZone, TimeZoneDatabase};
use jiff::Timestamp;

use crate::error::WorkflowError;

const ZONE_PREFIX: &str = "CRON_TZ=";

/// A parsed cron expression and the zone its fields are read in.
pub(crate) struct CronSchedule {
    schedule: cron::Schedule,
    zone: TimeZone,
}

impl CronSchedule {
    /// Parse a 5, 6 or 7 field cron expression with an optional `CRON_TZ=` prefix.
    pub(crate) fn parse(expr: &str) -> Result<Self, WorkflowError> {
        let invalid = |reason: String| {
            WorkflowError::InvalidDefinition(format!("invalid cron expression '{expr}': {reason}"))
        };
        let (zone, fields) = match expr.strip_prefix(ZONE_PREFIX) {
            None => (TimeZone::UTC, expr),
            Some(rest) => {
                let (name, fields) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                // The bundled database and not the host's, so that every relay on
                // one build computes the same fire instant.
                let zone = TimeZoneDatabase::bundled()
                    .get(name)
                    .ok()
                    // jiff reads `Etc/Unknown` as UTC.
                    .filter(|zone| !zone.is_unknown())
                    .ok_or_else(|| {
                        invalid(format!(
                            "unknown time zone '{name}', expected an IANA name such as 'America/New_York'"
                        ))
                    })?;
                (zone, fields)
            }
        };
        let schedule = normalize_cron(fields)
            .parse()
            .map_err(|e: cron::error::Error| invalid(e.to_string()))?;
        Ok(Self { schedule, zone })
    }

    /// The first fire instant strictly after `after`.
    ///
    /// Each local time fires once. One that a clock change skips does not fire,
    /// and one that it repeats fires only the first time.
    pub(crate) fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        // Wall-clock times are enumerated as if they were UTC, so the cron crate
        // never sees a clock change, and then placed in the zone.
        let offset = self
            .zone
            .to_offset(Timestamp::from_second(after.timestamp()).ok()?);
        let local = after + Duration::seconds(offset.seconds().into());
        self.candidates(local)
            .flatten()
            // During the repeated hour, wall times ahead of `after` already fired.
            .find(|instant| *instant > after)
    }

    /// The first instant of each wall time the fields name after `local`.
    ///
    /// Times that one clock change skips give a single `None` between them. Trying
    /// each would cost thousands of steps a year when the fields name no other time.
    fn candidates(
        &self,
        mut local: DateTime<Utc>,
    ) -> impl Iterator<Item = Option<DateTime<Utc>>> + '_ {
        std::iter::from_fn(move || {
            let wall = self.schedule.after(&local).next()?;
            let civil = Offset::UTC.to_datetime(Timestamp::from_second(wall.timestamp()).ok()?);
            let offset = match self.zone.to_ambiguous_timestamp(civil).offset() {
                AmbiguousOffset::Unambiguous { offset } => offset,
                AmbiguousOffset::Fold { before, .. } => before,
                AmbiguousOffset::Gap { after, .. } => {
                    let before_change = wall.timestamp() - i64::from(after.seconds());
                    let change = self
                        .zone
                        .following(Timestamp::from_second(before_change).ok()?)
                        .next()?;
                    // The cron search starts one second later, when the gap ends.
                    let last_skipped =
                        change.timestamp().as_second() + i64::from(after.seconds()) - 1;
                    local = DateTime::from_timestamp(last_skipped, 0)?;
                    return Some(None);
                }
            };
            local = wall;
            Some(Some(wall - Duration::seconds(offset.seconds().into())))
        })
    }
}

/// Normalize a cron expression to the 7-field format required by the `cron` crate.
///
/// - 5 fields (`min hour dom month dow`) → prepend `0` (sec), append `*` (year)
/// - 6 fields → append `*` (year)
/// - 7 fields → unchanged
pub(crate) fn normalize_cron(expr: &str) -> String {
    let field_count = expr.split_whitespace().count();
    match field_count {
        5 => format!("0 {expr} *"),
        6 => format!("{expr} *"),
        _ => expr.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().expect("timestamp")
    }

    /// The first `count` fires after `after`.
    fn fires(expr: &str, after: &str, count: usize) -> Vec<DateTime<Utc>> {
        let schedule = CronSchedule::parse(expr).expect("expression");
        std::iter::successors(schedule.next_after(at(after)), |t| schedule.next_after(*t))
            .take(count)
            .collect()
    }

    fn instants(expected: &[&str]) -> Vec<DateTime<Utc>> {
        expected.iter().map(|s| at(s)).collect()
    }

    #[test]
    fn zone_keeps_local_time_in_winter_and_summer() {
        let expr = "CRON_TZ=America/New_York 0 9 * * *";
        assert_eq!(
            fires(expr, "2026-01-15T00:00:00Z", 1),
            instants(&["2026-01-15T14:00:00Z"])
        );
        assert_eq!(
            fires(expr, "2026-07-15T00:00:00Z", 1),
            instants(&["2026-07-15T13:00:00Z"])
        );
    }

    #[test]
    fn zone_data_has_the_2026_rule_changes() {
        // Manitoba stayed on UTC-5 in November 2026.
        assert_eq!(
            fires(
                "CRON_TZ=America/Winnipeg 0 9 * * *",
                "2026-12-01T00:00:00Z",
                1
            ),
            instants(&["2026-12-01T14:00:00Z"])
        );
    }

    #[test]
    fn zone_decides_the_weekday() {
        // Monday 08:00 in Auckland is still Sunday in UTC.
        assert_eq!(
            fires(
                "CRON_TZ=Pacific/Auckland 0 8 * * MON",
                "2026-07-10T00:00:00Z",
                1
            ),
            instants(&["2026-07-12T20:00:00Z"])
        );
    }

    #[test]
    fn skipped_local_time_does_not_fire_that_day() {
        // New York goes from 02:00 to 03:00 on 2026-03-08.
        assert_eq!(
            fires(
                "CRON_TZ=America/New_York 30 2 * * *",
                "2026-03-07T00:00:00Z",
                2
            ),
            instants(&["2026-03-07T07:30:00Z", "2026-03-09T06:30:00Z"])
        );
    }

    #[test]
    fn repeated_local_time_fires_only_the_first_time() {
        // New York goes from 02:00 back to 01:00 on 2026-11-01.
        assert_eq!(
            fires(
                "CRON_TZ=America/New_York 30 1 * * *",
                "2026-11-01T00:00:00Z",
                2
            ),
            instants(&["2026-11-01T05:30:00Z", "2026-11-02T06:30:00Z"])
        );
        assert_eq!(
            fires(
                "CRON_TZ=America/New_York */30 * * * *",
                "2026-11-01T05:00:00Z",
                3
            ),
            instants(&[
                "2026-11-01T05:30:00Z",
                "2026-11-01T07:00:00Z",
                "2026-11-01T07:30:00Z"
            ])
        );
    }

    #[test]
    fn next_fire_does_not_depend_on_where_the_repeated_hour_is_entered() {
        // 01:10 the second time round: 01:30 already fired an hour ago.
        assert_eq!(
            fires(
                "CRON_TZ=America/New_York 30 1 * * *",
                "2026-11-01T06:10:00Z",
                1
            ),
            instants(&["2026-11-02T06:30:00Z"])
        );
    }

    #[test]
    fn half_hour_clock_change_fires_once() {
        // Lord Howe goes from 02:00 back to 01:30 on 2026-04-05.
        assert_eq!(
            fires(
                "CRON_TZ=Australia/Lord_Howe 45 1 * * *",
                "2026-04-04T00:00:00Z",
                2
            ),
            instants(&["2026-04-04T14:45:00Z", "2026-04-05T15:15:00Z"])
        );
    }

    #[test]
    fn without_a_zone_fires_exactly_as_the_cron_crate_does_in_utc() {
        for expr in [
            "0 9 * * *",
            "*/7 * * * 2-6",
            "*/20 30 1 * * *",
            "0 0 3 29 2 * *",
            "@daily",
        ] {
            for start in [
                "2026-03-08T06:59:59.5Z",
                "2026-11-01T05:00:00Z",
                "2026-12-31T23:59:59Z",
            ] {
                let expected: Vec<_> = normalize_cron(expr)
                    .parse::<cron::Schedule>()
                    .expect("schedule")
                    .after(&at(start))
                    .take(50)
                    .collect();
                assert_eq!(fires(expr, start, 50), expected, "{expr} after {start}");
            }
        }
    }

    #[test]
    fn schedule_with_no_fire_left_ends() {
        // The only time it names was skipped by a clock change.
        assert!(fires(
            "CRON_TZ=America/New_York 0 30 2 8 3 * 2026",
            "2026-01-01T00:00:00Z",
            1
        )
        .is_empty());
    }

    #[test]
    fn times_skipped_together_are_searched_as_one() {
        // Every second from 02:00 to 02:59:59, only on the days New York skips them.
        let schedule =
            CronSchedule::parse("CRON_TZ=America/New_York * * 2 8-14 3 SUN").expect("expression");
        let start = at("2026-01-01T00:00:00Z");
        assert_eq!(schedule.next_after(start), None);
        // One step for each year up to 2100, the last the cron crate knows.
        assert_eq!(schedule.candidates(start).count(), 75);
    }

    #[test]
    fn first_time_after_a_skipped_hour_fires() {
        // 03:00:00 is the first second New York's clocks show after 01:59:59.
        assert_eq!(
            fires(
                "CRON_TZ=America/New_York * * 2-3 * * *",
                "2026-03-08T05:00:00Z",
                2
            ),
            instants(&["2026-03-08T07:00:00Z", "2026-03-08T07:00:01Z"])
        );
    }

    #[test]
    fn unknown_or_missing_zone_is_refused() {
        for expr in [
            "CRON_TZ=Mars/Olympus 0 9 * * *",
            "CRON_TZ=Etc/Unknown 0 9 * * *",
            "CRON_TZ= 0 9 * * *",
            "CRON_TZ=0 9 * * *",
            "CRON_TZ=America/New_York",
            "CRON_TZ=America/New_York not-a-cron",
            "TZ=America/New_York 0 9 * * *",
        ] {
            assert!(CronSchedule::parse(expr).is_err(), "{expr}");
        }
        let err = CronSchedule::parse("CRON_TZ=Mars/Olympus 0 9 * * *")
            .err()
            .expect("error");
        assert!(
            err.to_string().contains("unknown time zone 'Mars/Olympus'"),
            "{err}"
        );
    }

    /// Relays that predate the prefix parse the whole expression like this. They
    /// must refuse it: reading it as UTC would fire the schedule a second time.
    #[test]
    fn relays_without_zone_support_refuse_the_prefix() {
        for fields in ["0 9 * * *", "0 0 9 * * *", "0 0 9 * * * *", "@daily"] {
            let expr = format!("CRON_TZ=America/New_York {fields}");
            assert!(CronSchedule::parse(&expr).is_ok(), "{expr}");
            assert!(
                normalize_cron(&expr).parse::<cron::Schedule>().is_err(),
                "{expr}"
            );
        }
    }
}
