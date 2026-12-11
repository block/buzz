//! Strictly linearizable in-flight batching for uncached channel-visibility reads.
//!
//! [`crate::AppState::channel_visibility_cache`] caches only `"private"` so an
//! `open -> private` transition on another pod never fails open across a TTL.
//! Joining an *already-started* `get_channel` read would open a subtler version
//! of the same hazard: a read that executed its `SELECT` just before an
//! `open -> private` commit could still hand `"open"` to a fan-out caller that
//! arrived *after* the commit while the query result was returning.
//!
//! `VisibilityFlights` avoids that completely by keeping two slots per channel:
//! - `active`: the single DB read currently executing. Later callers never
//!   consume its `"open"` result; they only wait for it to finish so at most
//!   one read runs per channel in the steady case.
//! - `waiting`: a pending batch collecting callers that arrived while `active`
//!   was running. Its DB read starts **only after** `active` completes and
//!   `waiting` is atomically promoted to `active` (clearing `waiting` so newer
//!   arrivals form a subsequent batch).
//!
//! Every caller therefore observes a database read whose `SELECT` began strictly
//! after the caller entered `read`, preserving strict linearizability across
//! `open -> private` transitions with zero post-flight retention while collapsing
//! an N-way concurrent burst into at most two sequential reads.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use buzz_core::tenant::CommunityId;
use buzz_db::DbError;
use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tokio::sync::watch;
use uuid::Uuid;

type Key = (CommunityId, Uuid);

/// Result broadcast to waiters of a `waiting` batch once its promoted read ends:
/// `None` while still pending, `Some(Some(visibility))` on `Ok`, `Some(None)` on
/// any `Err` (waiters fall back to their own read).
type BatchState = Option<Option<String>>;

#[derive(Clone)]
struct ActiveSlot {
    id: u64,
    done: watch::Receiver<bool>,
}

#[derive(Clone)]
struct WaitingSlot {
    id: u64,
    result: watch::Receiver<BatchState>,
}

enum ChannelSlot {
    Active(ActiveSlot),
    ActiveAndWaiting {
        active: ActiveSlot,
        waiting: WaitingSlot,
    },
    Waiting(WaitingSlot),
}

#[cfg(test)]
impl ChannelSlot {
    fn has_waiting(&self) -> bool {
        matches!(self, Self::ActiveAndWaiting { .. } | Self::Waiting(_))
    }
}

pub(crate) struct VisibilityFlights {
    slots: DashMap<Key, ChannelSlot>,
    next_id: AtomicU64,
    wait: Duration,
}

enum Role<'a> {
    /// No read was active; run `read` immediately.
    ActiveLeader(ActiveGuard<'a>),
    /// A read was active and no next batch existed; wait for `active` to end
    /// (up to `wait`), promote this batch to `active`, run `read`, and publish
    /// the outcome to everyone who joined while `active` was finishing.
    NextLeader {
        prev_done: watch::Receiver<bool>,
        guard: WaitingLeaderGuard<'a>,
        batch_tx: watch::Sender<BatchState>,
    },
    /// Joined a `waiting` batch whose DB read has not started yet.
    Waiter(watch::Receiver<BatchState>),
}

struct ActiveGuard<'a> {
    flights: &'a VisibilityFlights,
    key: Key,
    id: u64,
    done_tx: watch::Sender<bool>,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        if let Entry::Occupied(mut entry) = self.flights.slots.entry(self.key) {
            match entry.get() {
                ChannelSlot::Active(active) if active.id == self.id => {
                    entry.remove();
                }
                ChannelSlot::ActiveAndWaiting { active, waiting } if active.id == self.id => {
                    let waiting = waiting.clone();
                    *entry.get_mut() = ChannelSlot::Waiting(waiting);
                }
                _ => {}
            }
        }
        let _ = self.done_tx.send_replace(true);
    }
}

struct WaitingLeaderGuard<'a> {
    flights: &'a VisibilityFlights,
    key: Key,
    id: u64,
    promoted: bool,
}

impl<'a> WaitingLeaderGuard<'a> {
    /// Atomically end the `waiting` collection window (so no later caller can
    /// join this batch once its DB read starts) and install a fresh `active`
    /// slot if none is currently running.
    fn promote_to_active(mut self) -> Option<ActiveGuard<'a>> {
        self.promoted = true;
        let flights = self.flights;
        let key = self.key;
        let batch_id = self.id;
        if let Entry::Occupied(mut entry) = flights.slots.entry(key) {
            match entry.get() {
                ChannelSlot::Waiting(waiting) if waiting.id == batch_id => {
                    let active_id = flights.next_id.fetch_add(1, Ordering::Relaxed);
                    let (done_tx, done_rx) = watch::channel(false);
                    *entry.get_mut() = ChannelSlot::Active(ActiveSlot {
                        id: active_id,
                        done: done_rx,
                    });
                    return Some(ActiveGuard {
                        flights,
                        key,
                        id: active_id,
                        done_tx,
                    });
                }
                ChannelSlot::ActiveAndWaiting { active, waiting } if waiting.id == batch_id => {
                    let active = active.clone();
                    *entry.get_mut() = ChannelSlot::Active(active);
                }
                _ => {}
            }
        }
        None
    }
}

impl Drop for WaitingLeaderGuard<'_> {
    fn drop(&mut self) {
        if self.promoted {
            return;
        }
        if let Entry::Occupied(mut entry) = self.flights.slots.entry(self.key) {
            match entry.get() {
                ChannelSlot::Waiting(waiting) if waiting.id == self.id => {
                    entry.remove();
                }
                ChannelSlot::ActiveAndWaiting { active, waiting } if waiting.id == self.id => {
                    let active = active.clone();
                    *entry.get_mut() = ChannelSlot::Active(active);
                }
                _ => {}
            }
        }
    }
}

impl VisibilityFlights {
    pub(crate) fn new(wait: Duration) -> Self {
        Self {
            slots: DashMap::new(),
            next_id: AtomicU64::new(0),
            wait,
        }
    }

    pub(crate) async fn read<F, Fut>(&self, key: Key, read: F) -> Result<String, DbError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<String, DbError>>,
    {
        let role = match self.slots.entry(key) {
            Entry::Vacant(vacant) => {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                let (done_tx, done_rx) = watch::channel(false);
                vacant.insert(ChannelSlot::Active(ActiveSlot { id, done: done_rx }));
                Role::ActiveLeader(ActiveGuard {
                    flights: self,
                    key,
                    id,
                    done_tx,
                })
            }
            Entry::Occupied(mut entry) => {
                let step = match entry.get() {
                    ChannelSlot::ActiveAndWaiting { waiting, .. }
                    | ChannelSlot::Waiting(waiting) => Err(waiting.result.clone()),
                    ChannelSlot::Active(active) => Ok(active.clone()),
                };
                match step {
                    Err(batch_rx) => Role::Waiter(batch_rx),
                    Ok(active) => {
                        let prev_done = active.done.clone();
                        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                        let (batch_tx, batch_rx) = watch::channel(None);
                        *entry.get_mut() = ChannelSlot::ActiveAndWaiting {
                            active,
                            waiting: WaitingSlot {
                                id,
                                result: batch_rx,
                            },
                        };
                        Role::NextLeader {
                            prev_done,
                            guard: WaitingLeaderGuard {
                                flights: self,
                                key,
                                id,
                                promoted: false,
                            },
                            batch_tx,
                        }
                    }
                }
            }
        };

        match role {
            Role::ActiveLeader(active_guard) => {
                metrics::counter!("buzz_visibility_flights_total", "outcome" => "leader")
                    .increment(1);
                let res = read().await;
                drop(active_guard);
                res
            }
            Role::NextLeader {
                mut prev_done,
                guard,
                batch_tx,
            } => {
                let completed_in_time =
                    tokio::time::timeout(self.wait, prev_done.wait_for(|&done| done))
                        .await
                        .is_ok();
                // Close the batch window before starting `read()` so every
                // waiter in this batch arrived strictly before our SELECT.
                let active_guard = guard.promote_to_active();
                let outcome = if completed_in_time {
                    "batched_leader"
                } else {
                    "batched_leader_timeout"
                };
                metrics::counter!("buzz_visibility_flights_total", "outcome" => outcome)
                    .increment(1);
                let res = read().await;
                drop(active_guard);
                let _ = batch_tx.send_replace(Some(res.as_ref().ok().cloned()));
                res
            }
            Role::Waiter(mut batch_rx) => {
                let waited = tokio::time::timeout(self.wait, batch_rx.wait_for(Option::is_some))
                    .await
                    .map(|seen| seen.map(|guard| guard.clone().flatten()));
                let fallback_reason = match waited {
                    Ok(Ok(Some(vis))) => {
                        metrics::counter!("buzz_visibility_flights_total", "outcome" => "shared")
                            .increment(1);
                        return Ok(vis);
                    }
                    Ok(Ok(None)) => "leader_failed",
                    Ok(Err(_)) => "leader_cancelled",
                    Err(_) => "leader_slow",
                };
                metrics::counter!("buzz_visibility_flights_total", "outcome" => fallback_reason)
                    .increment(1);
                read().await
            }
        }
    }

    #[cfg(test)]
    fn slot_count(&self) -> usize {
        self.slots.len()
    }
}

#[cfg(test)]
mod tests {
    use super::VisibilityFlights;
    use buzz_core::tenant::CommunityId;
    use buzz_db::DbError;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::{Barrier, Notify};
    use uuid::Uuid;

    fn test_key(seed: u128) -> (CommunityId, Uuid) {
        (
            CommunityId::from_uuid(Uuid::from_u128(seed)),
            Uuid::from_u128(seed + 100),
        )
    }

    #[tokio::test]
    async fn caller_arriving_after_open_to_private_flip_never_receives_pre_flip_open() {
        let flights = Arc::new(VisibilityFlights::new(Duration::from_secs(5)));
        let is_private = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let first_snapped = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let key = test_key(1);

        // Flight 1 executes its SELECT while the channel is still open, then
        // pauses before returning its result.
        let pre_flip = {
            let flights = Arc::clone(&flights);
            let is_private = Arc::clone(&is_private);
            let calls = Arc::clone(&calls);
            let first_snapped = Arc::clone(&first_snapped);
            let release_first = Arc::clone(&release_first);
            tokio::spawn(async move {
                flights
                    .read(key, || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let vis = if is_private.load(Ordering::SeqCst) {
                            "private"
                        } else {
                            "open"
                        };
                        first_snapped.notify_one();
                        release_first.notified().await;
                        Ok(vis.to_string())
                    })
                    .await
            })
        };

        first_snapped.notified().await;
        // Channel flips to private in Postgres while Flight 1 is still returning.
        is_private.store(true, Ordering::SeqCst);

        // Two callers arrive AFTER the flip while Flight 1 is still in flight.
        // Neither may be handed Flight 1's stale `"open"`, and the two must
        // coalesce their follow-up read into a single Flight 2.
        let ready = Arc::new(Barrier::new(3));
        let mut post_flip_callers = Vec::new();
        for _ in 0..2 {
            let flights = Arc::clone(&flights);
            let is_private = Arc::clone(&is_private);
            let calls = Arc::clone(&calls);
            let ready = Arc::clone(&ready);
            post_flip_callers.push(tokio::spawn(async move {
                ready.wait().await;
                flights
                    .read(key, || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(if is_private.load(Ordering::SeqCst) {
                            "private".to_string()
                        } else {
                            "open".to_string()
                        })
                    })
                    .await
            }));
        }
        ready.wait().await;
        // Give both post-flip tasks a turn to register in `waiting` before releasing Flight 1.
        while flights.slots.get(&key).is_none_or(|s| !s.has_waiting()) {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;

        release_first.notify_one();

        assert_eq!(pre_flip.await.expect("join pre").expect("vis"), "open");
        for h in post_flip_callers {
            assert_eq!(
                h.await.expect("join post").expect("vis"),
                "private",
                "post-flip caller must never receive pre-flip open"
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "Flight 1 + one coalesced post-flip Flight 2 = 2 reads total"
        );
        assert_eq!(flights.slot_count(), 0, "zero post-flight retention");
    }

    #[tokio::test]
    async fn concurrent_burst_while_active_coalesces_into_one_follow_up_read() {
        let flights = Arc::new(VisibilityFlights::new(Duration::from_secs(5)));
        let calls = Arc::new(AtomicUsize::new(0));
        let active_entered = Arc::new(Notify::new());
        let release_active = Arc::new(Notify::new());
        let key = test_key(10);

        let leader = {
            let flights = Arc::clone(&flights);
            let calls = Arc::clone(&calls);
            let active_entered = Arc::clone(&active_entered);
            let release_active = Arc::clone(&release_active);
            tokio::spawn(async move {
                flights
                    .read(key, || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        active_entered.notify_one();
                        release_active.notified().await;
                        Ok("open".to_string())
                    })
                    .await
            })
        };
        active_entered.notified().await;

        let entered_batch = Arc::new(AtomicUsize::new(0));
        let mut burst = Vec::new();
        for _ in 0..8 {
            let flights = Arc::clone(&flights);
            let calls = Arc::clone(&calls);
            let entered_batch = Arc::clone(&entered_batch);
            burst.push(tokio::spawn(async move {
                entered_batch.fetch_add(1, Ordering::SeqCst);
                flights
                    .read(key, || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok("open".to_string())
                    })
                    .await
            }));
        }
        while entered_batch.load(Ordering::SeqCst) < 8 {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        release_active.notify_one();

        assert_eq!(leader.await.expect("leader").expect("vis"), "open");
        for h in burst {
            assert_eq!(h.await.expect("burst").expect("vis"), "open");
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "1 active + 8 concurrent callers = 2 DB reads total"
        );
        assert_eq!(flights.slot_count(), 0);
    }

    #[tokio::test]
    async fn cancelled_next_leader_releases_waiter_to_read_independently() {
        let flights = Arc::new(VisibilityFlights::new(Duration::from_secs(5)));
        let calls = Arc::new(AtomicUsize::new(0));
        let active_entered = Arc::new(Notify::new());
        let release_active = Arc::new(Notify::new());
        let key = test_key(20);

        let active = {
            let flights = Arc::clone(&flights);
            let active_entered = Arc::clone(&active_entered);
            let release_active = Arc::clone(&release_active);
            tokio::spawn(async move {
                flights
                    .read(key, || async move {
                        active_entered.notify_one();
                        release_active.notified().await;
                        Ok("open".to_string())
                    })
                    .await
            })
        };
        active_entered.notified().await;

        // First arrival becomes NextLeader, then gets aborted.
        let next_leader = {
            let flights = Arc::clone(&flights);
            tokio::spawn(async move {
                flights
                    .read(key, || async move { Ok("open".to_string()) })
                    .await
            })
        };
        while flights.slots.get(&key).is_none_or(|s| !s.has_waiting()) {
            tokio::task::yield_now().await;
        }

        // Second arrival joins `waiting` as a Waiter.
        let waiter = {
            let flights = Arc::clone(&flights);
            let calls = Arc::clone(&calls);
            tokio::spawn(async move {
                flights
                    .read(key, || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok("open".to_string())
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;

        next_leader.abort();
        let _ = next_leader.await;
        release_active.notify_one();
        let _ = active.await;

        assert_eq!(waiter.await.expect("waiter").expect("fallback vis"), "open");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(flights.slot_count(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn waiter_stops_waiting_for_hung_leader_at_deadline() {
        let flights = Arc::new(VisibilityFlights::new(Duration::from_secs(3)));
        let key = test_key(30);

        // Active leader hangs forever.
        let _hung_active = {
            let flights = Arc::clone(&flights);
            tokio::spawn(async move {
                flights
                    .read(key, std::future::pending::<Result<String, DbError>>)
                    .await
            })
        };
        tokio::task::yield_now().await;

        // NextLeader also hangs waiting for active, then hangs its read.
        let _hung_next = {
            let flights = Arc::clone(&flights);
            tokio::spawn(async move {
                flights
                    .read(key, std::future::pending::<Result<String, DbError>>)
                    .await
            })
        };
        tokio::task::yield_now().await;

        let started = tokio::time::Instant::now();
        let fallback = flights
            .read(key, || async { Ok("open".to_string()) })
            .await
            .expect("fallback succeeds");
        assert_eq!(fallback, "open");
        assert_eq!(started.elapsed(), Duration::from_secs(3));
    }

    #[tokio::test]
    async fn failed_batch_leader_causes_waiter_to_retry_independently() {
        let flights = Arc::new(VisibilityFlights::new(Duration::from_secs(5)));
        let calls = Arc::new(AtomicUsize::new(0));
        let active_entered = Arc::new(Notify::new());
        let release_active = Arc::new(Notify::new());
        let key = test_key(40);

        let active = {
            let flights = Arc::clone(&flights);
            let active_entered = Arc::clone(&active_entered);
            let release_active = Arc::clone(&release_active);
            tokio::spawn(async move {
                flights
                    .read(key, || async move {
                        active_entered.notify_one();
                        release_active.notified().await;
                        Ok("open".to_string())
                    })
                    .await
            })
        };
        active_entered.notified().await;

        let next_leader = {
            let flights = Arc::clone(&flights);
            let calls = Arc::clone(&calls);
            tokio::spawn(async move {
                flights
                    .read(key, || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Err(DbError::InvalidData("transient failure".into()))
                    })
                    .await
            })
        };
        while flights.slots.get(&key).is_none_or(|s| !s.has_waiting()) {
            tokio::task::yield_now().await;
        }

        let waiter = {
            let flights = Arc::clone(&flights);
            let calls = Arc::clone(&calls);
            tokio::spawn(async move {
                flights
                    .read(key, || async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok("open".to_string())
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;
        release_active.notify_one();

        let _ = active.await;
        assert!(next_leader.await.expect("next_leader").is_err());
        assert_eq!(waiter.await.expect("waiter").expect("retry ok"), "open");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(flights.slot_count(), 0);
    }
}
