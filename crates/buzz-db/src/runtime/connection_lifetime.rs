//! Spread connection retirement across a window before `max_lifetime`.
//!
//! sqlx 0.9 retires a connection once it outlives one fixed `max_lifetime`.
//! A load burst opens many connections in the same few seconds, so with a
//! fixed lifetime they all close in the same few seconds too, and the next
//! burst re-dials them from cold (TCP+TLS+SCRAM per connection, on the
//! request path). [`ConnectionLifetime`] gives each connection its own
//! retirement point in `[max_lifetime - jitter, max_lifetime]`, checked in
//! the pools' `after_release` hooks: retiring on release closes a connection
//! after its request is done, and sqlx's floor maintenance dials any
//! replacement in the background. sqlx's own `max_lifetime` check stays the
//! ceiling, and its reaper still closes connections that sit idle past it.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::DbPoolRole;

/// Retirement policy for one pool (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnectionLifetime {
    max: Duration,
    jitter: Duration,
}

/// Resolution at which a connection's creation time is read back from
/// sqlx's `age`. Each release recomputes creation as `now - age`, which
/// wobbles by the microseconds between sqlx's clock read and ours; reading
/// it at this resolution keeps the connection's retirement point stable in
/// all but a tiny fraction of releases. A rare bucket flip only moves the
/// point once, and it stays inside the window.
const CREATION_RESOLUTION_MS: u128 = 10;

impl ConnectionLifetime {
    /// Policy for `max_lifetime_secs` with a retirement window of
    /// `jitter_secs`, clamped to the lifetime.
    pub(crate) fn new(max_lifetime_secs: u64, jitter_secs: u64) -> Self {
        // Pin the clock anchor before the pool dials its first connection,
        // so every connection is created after it (see `retire_on_release`).
        anchor();
        Self {
            max: Duration::from_secs(max_lifetime_secs),
            jitter: Duration::from_secs(jitter_secs.min(max_lifetime_secs)),
        }
    }

    /// The hard ceiling to hand sqlx as `max_lifetime`.
    pub(crate) fn max(&self) -> Duration {
        self.max
    }

    /// Whether a connection of `age` should close instead of returning to
    /// the pool. Counts each retirement in
    /// `buzz_db_pool_lifetime_retired_total` by `pool_role`.
    pub(crate) fn retire_on_release(&self, age: Duration, pool_role: DbPoolRole) -> bool {
        if self.jitter.is_zero() {
            // sqlx's fixed `max_lifetime` check already covers this case.
            return false;
        }
        let created = Instant::now()
            .checked_sub(age)
            .map_or(Duration::ZERO, |created| {
                created.saturating_duration_since(anchor())
            });
        let retire = age >= self.retire_at(created);
        if retire {
            metrics::counter!("buzz_db_pool_lifetime_retired_total", "pool_role" => pool_role.as_str())
                .increment(1);
        }
        retire
    }

    /// The age at which a connection created `created` after the process
    /// anchor retires: a point in `[max - jitter, max]` that depends only on
    /// its creation time, so it is the same on every release of that
    /// connection and differs between connections created together.
    fn retire_at(&self, created: Duration) -> Duration {
        let bucket = (created.as_millis() / CREATION_RESOLUTION_MS) as u64;
        let fraction = (splitmix64(bucket) >> 11) as f64 / (1u64 << 53) as f64;
        self.max - self.jitter + self.jitter.mul_f64(fraction)
    }
}

/// Process-wide clock origin for connection creation times.
fn anchor() -> Instant {
    static ANCHOR: OnceLock<Instant> = OnceLock::new();
    *ANCHOR.get_or_init(Instant::now)
}

/// SplitMix64 finalizer: spreads adjacent creation buckets uniformly over
/// `u64`, so connections dialed milliseconds apart get unrelated retirement
/// points.
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_is_clamped_to_the_lifetime() {
        let lifetime = ConnectionLifetime::new(30, 120);
        assert_eq!(lifetime.max(), Duration::from_secs(30));
        assert_eq!(lifetime.jitter, Duration::from_secs(30));
    }

    #[test]
    fn retirement_points_stay_inside_the_window_and_spread_across_it() {
        let lifetime = ConnectionLifetime::new(300, 60);
        let start = Duration::from_secs(240);
        let end = Duration::from_secs(300);
        // A burst: 200 connections dialed 10ms apart over two seconds.
        let points: Vec<Duration> = (0..200)
            .map(|i| lifetime.retire_at(Duration::from_millis(5_000 + i * 10)))
            .collect();
        assert!(points.iter().all(|p| (start..=end).contains(p)));
        let earliest = points.iter().min().copied().unwrap_or(end);
        let latest = points.iter().max().copied().unwrap_or(start);
        assert!(
            earliest < start + Duration::from_secs(6) && latest > end - Duration::from_secs(6),
            "a burst must spread over the window, got {earliest:?}..{latest:?}"
        );
    }

    #[test]
    fn a_connection_keeps_its_retirement_point_across_releases() {
        let lifetime = ConnectionLifetime::new(300, 60);
        let created = Duration::from_millis(12_340);
        let point = lifetime.retire_at(created);
        for wobble_us in [0, 1, 50, 999] {
            assert_eq!(
                lifetime.retire_at(created + Duration::from_micros(wobble_us)),
                point
            );
        }
    }

    #[test]
    fn retires_only_inside_the_window() {
        let lifetime = ConnectionLifetime::new(300, 60);
        assert!(!lifetime.retire_on_release(Duration::from_secs(239), DbPoolRole::Writer));
        assert!(lifetime.retire_on_release(Duration::from_secs(300), DbPoolRole::Writer));
    }

    #[test]
    fn zero_jitter_leaves_retirement_to_sqlx() {
        let lifetime = ConnectionLifetime::new(300, 0);
        assert!(!lifetime.retire_on_release(Duration::from_secs(10_000), DbPoolRole::Writer));
    }
}
