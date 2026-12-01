//! Spread connection retirement across a window before `max_lifetime`.
//!
//! sqlx 0.9 retires a connection once it outlives one fixed `max_lifetime`.
//! A load burst opens many connections in the same few seconds, so with a
//! fixed lifetime they all close in the same few seconds too, and the next
//! burst re-dials them from cold (TCP+TLS+SCRAM per connection, on the
//! request path). [`ConnectionLifetime`] gives each connection its own
//! retirement point in `[max_lifetime - jitter, max_lifetime]`, checked in
//! the pools' `after_release` hooks: retiring on release closes a connection
//! after its request is done. Below the pool's `min_connections` floor,
//! sqlx's floor maintenance dials the replacement in the background. Above
//! the floor nothing replaces it until a later checkout finds the idle queue
//! empty and dials on the request path, which a spread of retirement points
//! turns from one cliff into occasional dials across the window. sqlx's
//! `max_lifetime` still applies, but
//! sqlx checks it only on release and in its reaper pass, not on idle
//! checkout, so a connection past it is recycled on release or at the next
//! reaper pass.
//!
//! The check runs whenever a connection is released, which covers idle
//! connections too while the pool serves any traffic: sqlx's idle queue is
//! FIFO, so each checkout takes the connection that has been idle longest,
//! and a trickle of queries cycles every idle connection through release.
//! A pool with no traffic at all is left to sqlx's reaper, which runs every
//! `min(max_lifetime, idle_timeout)` and closes idle connections past
//! `max_lifetime` in one pass, so an untouched cohort closes at an age of up
//! to about twice `max_lifetime`. (The reaper re-queues each connection it
//! keeps with a fresh idle timestamp, so with `idle_timeout` above
//! `max_lifetime` it never closes one for idleness.) That costs nothing
//! until traffic returns, and a connection past
//! its point is closed by then whether or not points were spread. Spreading
//! retirement inside the reaper itself would need a per-connection deadline
//! in sqlx's own maintenance, which sqlx 0.9 does not offer.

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
/// sqlx's `age`, in nanoseconds.
///
/// sqlx 0.9 keeps no per-connection state a hook can attach to, so a
/// connection's retirement point is a hash of its creation instant, which
/// sqlx records when the connection is established. Each check recomputes
/// that instant as `now - age`. The two clock reads are a synchronous call
/// apart, almost always well under this resolution, so the recomputed
/// instant almost always lands in one of two adjacent buckets. A thread
/// preempted between the reads gets a fresh draw instead, still inside the
/// window, so a connection's point can move but never leaves it. Two
/// connections share
/// a point only if they were established within the same 10 µs.
const CREATION_RESOLUTION_NS: u128 = 10_000;

impl ConnectionLifetime {
    /// Policy for `max_lifetime_secs` with a retirement window of
    /// `jitter_secs`, clamped to the lifetime. A window wider than half the
    /// lifetime is allowed but logged: it lets some connections retire soon
    /// after they open, which costs reconnects without spreading them more.
    pub(crate) fn new(max_lifetime_secs: u64, jitter_secs: u64) -> Self {
        if jitter_secs > max_lifetime_secs / 2 {
            tracing::warn!(
                max_lifetime_secs,
                jitter_secs,
                "connection lifetime jitter exceeds half the lifetime; some connections will retire soon after opening"
            );
        }
        // Pin the clock anchor before the pool dials its first connection,
        // so every connection is created after it (see `retire_on_release`).
        anchor();
        Self {
            max: Duration::from_secs(max_lifetime_secs),
            jitter: Duration::from_secs(jitter_secs.min(max_lifetime_secs)),
        }
    }

    /// The lifetime to hand sqlx as `max_lifetime`: connections older than
    /// this are recycled on release or at the next reaper pass.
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
    /// anchor retires: a point in `[max - jitter, max]` derived from its
    /// creation time. Because the creation time is recomputed on each check,
    /// a connection's point is approximately fixed: almost always one of two
    /// candidates, and always in the window (see [`CREATION_RESOLUTION_NS`]).
    /// Connections created together get different points.
    fn retire_at(&self, created: Duration) -> Duration {
        let bucket = (created.as_nanos() / CREATION_RESOLUTION_NS) as u64;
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
    fn a_sub_millisecond_burst_spreads_across_the_window() {
        let lifetime = ConnectionLifetime::new(300, 60);
        let start = Duration::from_secs(240);
        let end = Duration::from_secs(300);
        // Parallel dials: 500 connections established 20µs apart, 10ms total.
        let mut points: Vec<Duration> = (0..500)
            .map(|i| lifetime.retire_at(Duration::from_micros(7_000_000 + i * 20)))
            .collect();
        assert!(points.iter().all(|p| (start..=end).contains(p)));
        points.sort();
        points.dedup();
        assert_eq!(points.len(), 500, "every connection gets its own point");
        // Each sixth of the window holds a share of the burst.
        for sixth in 0..6u32 {
            let from = start + Duration::from_secs(10) * sixth;
            let to = from + Duration::from_secs(10);
            let n = points.iter().filter(|p| (from..to).contains(p)).count();
            assert!((40..=130).contains(&n), "{n} points in sixth {sixth}");
        }
    }

    #[test]
    fn a_connection_keeps_its_retirement_point_across_releases() {
        let lifetime = ConnectionLifetime::new(300, 60);
        let created = Duration::from_millis(12_340);
        let point = lifetime.retire_at(created);
        // The two clock reads differ by far less than the resolution.
        for wobble_ns in [0, 1, 100, 999] {
            assert_eq!(
                lifetime.retire_at(created + Duration::from_nanos(wobble_ns)),
                point
            );
        }
    }

    #[test]
    fn a_connection_on_a_bucket_boundary_has_at_most_two_points_both_in_the_window() {
        // sqlx reads `age` a synchronous call before this module reads the
        // clock, so the recomputed creation instant is late by well under
        // the resolution: it lands in the true bucket or the next one.
        let lifetime = ConnectionLifetime::new(300, 60);
        let window = Duration::from_secs(240)..=Duration::from_secs(300);
        let boundary = Duration::from_millis(12_340);
        let mut points: Vec<Duration> = [0, 50, 100, 500]
            .into_iter()
            .flat_map(|ns| {
                [
                    boundary - Duration::from_nanos(1) + Duration::from_nanos(ns),
                    boundary + Duration::from_nanos(ns),
                ]
            })
            .map(|created| lifetime.retire_at(created))
            .collect();
        points.sort();
        points.dedup();
        assert!(points.len() <= 2, "{points:?}");
        assert!(points.iter().all(|p| window.contains(p)), "{points:?}");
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
