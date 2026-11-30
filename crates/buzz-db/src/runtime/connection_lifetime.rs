//! Spread connection retirement across a window before `max_lifetime`.
//!
//! sqlx 0.9 retires a connection once it outlives one fixed `max_lifetime`.
//! A load burst opens many connections in the same few seconds, so with a
//! fixed lifetime they all close in the same few seconds too, and the next
//! burst re-dials them from cold (TCP+TLS+SCRAM per connection, on the
//! request path). [`ConnectionLifetime`] gives each connection its own
//! retirement point in `[max_lifetime - jitter, max_lifetime]`.
//!
//! The point is checked in two places, both off the request path:
//! - The pools' `after_release` hooks, when a request returns a busy
//!   connection. The request is already done, and sqlx's floor maintenance
//!   dials any replacement in the background.
//! - [`spawn_idle_sweep`], for connections that sit idle. sqlx's own reaper
//!   wakes once per `max_lifetime` and closes every idle connection past it
//!   in one pass, so a cohort that warms in a burst and then goes quiet would
//!   still close together. The sweep returns each idle connection through the
//!   same release hook at a cadence finer than the window.
//!
//! sqlx's `max_lifetime` stays the hard ceiling.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use sqlx::PgPool;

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
/// apart, well under this resolution, so the recomputed instant lands in at
/// most two adjacent buckets. A connection's point is therefore one of at
/// most two independent draws, both inside the window. Two connections share
/// a point only if they were established within the same 10 µs.
const CREATION_RESOLUTION_NS: u128 = 10_000;

/// Bounds on [`ConnectionLifetime::idle_sweep_interval`].
const MIN_IDLE_SWEEP_INTERVAL: Duration = Duration::from_millis(100);
const MAX_IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(10);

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

    /// How often [`spawn_idle_sweep`] checks idle connections: a tenth of
    /// the window, within [`MIN_IDLE_SWEEP_INTERVAL`] and
    /// [`MAX_IDLE_SWEEP_INTERVAL`]. `None` when jitter is off.
    fn idle_sweep_interval(&self) -> Option<Duration> {
        (!self.jitter.is_zero())
            .then(|| (self.jitter / 10).clamp(MIN_IDLE_SWEEP_INTERVAL, MAX_IDLE_SWEEP_INTERVAL))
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
        let bucket = (created.as_nanos() / CREATION_RESOLUTION_NS) as u64;
        let fraction = (splitmix64(bucket) >> 11) as f64 / (1u64 << 53) as f64;
        self.max - self.jitter + self.jitter.mul_f64(fraction)
    }
}

/// Retire `pool`'s idle connections at their own points (see the module
/// docs). Every [`ConnectionLifetime::idle_sweep_interval`], it takes each
/// idle connection once and returns it through the pool's release path,
/// which runs the `after_release` retirement check. Returns are awaited one
/// at a time, so the sweep holds at most one connection out of the idle
/// queue, for the round trip of sqlx's release ping. sqlx's idle queue is
/// FIFO, so a pass of `num_idle` takes visits each idle connection once.
///
/// A no-op when jitter is off. Must be called inside a Tokio runtime. The
/// task holds a pool handle and ends when the pool is closed.
pub(crate) fn spawn_idle_sweep(pool: PgPool, lifetime: ConnectionLifetime) {
    let Some(interval) = lifetime.idle_sweep_interval() else {
        return;
    };
    let mut closed = pool.close_event();
    tokio::spawn(async move {
        let _ = closed
            .do_until(async {
                let mut ticks = tokio::time::interval(interval);
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    ticks.tick().await;
                    sweep_idle_once(&pool).await;
                }
            })
            .await;
    });
}

/// One sweep pass over `pool`'s idle connections (see [`spawn_idle_sweep`]).
async fn sweep_idle_once(pool: &PgPool) {
    for _ in 0..pool.num_idle() {
        let Some(mut conn) = pool.try_acquire() else {
            return;
        };
        // What dropping the connection would do, but awaited, so the next
        // take does not pull a second connection out of the idle queue.
        conn.return_to_pool().await;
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
    fn idle_sweep_runs_well_inside_the_window() {
        assert_eq!(ConnectionLifetime::new(300, 0).idle_sweep_interval(), None);
        assert_eq!(
            ConnectionLifetime::new(300, 60).idle_sweep_interval(),
            Some(Duration::from_secs(6))
        );
        assert_eq!(
            ConnectionLifetime::new(4, 1).idle_sweep_interval(),
            Some(MIN_IDLE_SWEEP_INTERVAL)
        );
        assert_eq!(
            ConnectionLifetime::new(3_600, 600).idle_sweep_interval(),
            Some(MAX_IDLE_SWEEP_INTERVAL)
        );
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
