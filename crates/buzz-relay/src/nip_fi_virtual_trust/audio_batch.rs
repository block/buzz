//! Share fresh audio grant reads among frames already waiting on this pod.
use super::Grant;
use buzz_db::nip_fi_virtual::LiveGrant;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Minimum interval between `warn!` logs when batched virtual grant reads fail,
/// preventing per-packet log storms during a database outage.
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(5);

/// Outcome of checking a virtual audio socket's grant for one or more frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioFrameVerdict {
    /// The captured grant generation is still current in shared storage.
    Admitted,
    /// The grant was retired; the socket has been disconnected and its loop
    /// should exit immediately without issuing further reads.
    Revoked,
    /// Shared storage could not be read; drop the frame(s) and keep the socket.
    Unavailable,
}

type BatchResult = Result<HashMap<[u8; 32], LiveGrant>, String>;

struct GrantWaiter {
    grant: Grant,
    tx: tokio::sync::oneshot::Sender<Result<bool, ()>>,
}

/// Zero-TTL per-community coalescer for concurrent live virtual-grant reads.
///
/// A query already in flight when a caller arrives never answers that caller;
/// instead the caller waits for the next batched query, which starts strictly
/// after the caller arrived and deduplicates every waiting principal into one
/// primary-database read (`WHERE community_id = $1 AND pubkey = ANY($2)`).
/// This preserves strict per-frame freshness (zero TTL, zero stale reads)
/// while bounding writer-pool usage to at most one connection per active
/// community.
#[derive(Default)]
pub(crate) struct VirtualGrantBatcher {
    communities: std::sync::Mutex<HashMap<buzz_core::CommunityId, Vec<GrantWaiter>>>,
    last_error_log: std::sync::Mutex<Option<Instant>>,
}

impl VirtualGrantBatcher {
    /// Verify that `(community, principal)` still holds `generation` via a
    /// fresh primary-database read that starts strictly after this call.
    pub(crate) async fn check(
        self: &Arc<Self>,
        db: &buzz_db::Db,
        community: buzz_core::CommunityId,
        grant: Grant,
    ) -> Result<bool, ()> {
        let db = db.clone();
        self.check_with(community, grant, move |community, keys| {
            let db = db.clone();
            async move {
                db.nip_fi_virtual_grants_batch(buzz_db::Scope::Home(community), &keys)
                    .await
                    .map(|rows| rows.into_iter().collect())
                    .map_err(|error| error.to_string())
            }
        })
        .await
    }

    /// Verify a batch of grants for `community` together so all callers enter
    /// one deduplicated primary-database read starting strictly after this call.
    pub(crate) async fn check_batch(
        self: &Arc<Self>,
        db: &buzz_db::Db,
        community: buzz_core::CommunityId,
        grants: Vec<Grant>,
    ) -> Vec<Result<bool, ()>> {
        let db = db.clone();
        self.check_batch_with(community, grants, move |community, keys| {
            let db = db.clone();
            async move {
                db.nip_fi_virtual_grants_batch(buzz_db::Scope::Home(community), &keys)
                    .await
                    .map(|rows| rows.into_iter().collect())
                    .map_err(|error| error.to_string())
            }
        })
        .await
    }

    /// Coalescing core parameterized over the authoritative batch reader so
    /// unit tests and the local performance harness drive the exact production
    /// state machine.
    async fn check_with<F, Fut>(
        self: &Arc<Self>,
        community: buzz_core::CommunityId,
        grant: Grant,
        fetch: F,
    ) -> Result<bool, ()>
    where
        F: Fn(buzz_core::CommunityId, Vec<[u8; 32]>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = BatchResult> + Send,
    {
        self.check_batch_with(community, vec![grant], fetch)
            .await
            .into_iter()
            .next()
            .unwrap_or(Err(()))
    }

    async fn check_batch_with<F, Fut>(
        self: &Arc<Self>,
        community: buzz_core::CommunityId,
        grants: Vec<Grant>,
        fetch: F,
    ) -> Vec<Result<bool, ()>>
    where
        F: Fn(buzz_core::CommunityId, Vec<[u8; 32]>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = BatchResult> + Send,
    {
        if grants.is_empty() {
            return Vec::new();
        }
        let mut waiters = Vec::with_capacity(grants.len());
        let mut receivers = Vec::with_capacity(grants.len());
        for grant in grants {
            let (tx, rx) = tokio::sync::oneshot::channel();
            waiters.push(GrantWaiter { grant, tx });
            receivers.push(rx);
        }
        let should_spawn = {
            let mut map = self
                .communities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match map.entry(community) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().extend(waiters);
                    false
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(waiters);
                    true
                }
            }
        };

        if should_spawn {
            let batcher = Arc::clone(self);
            tokio::spawn(async move {
                batcher.drive_community(community, fetch).await;
            });
        }

        let mut results = Vec::with_capacity(receivers.len());
        for rx in receivers {
            results.push(rx.await.unwrap_or(Err(())));
        }
        results
    }

    async fn drive_community<F, Fut>(&self, community: buzz_core::CommunityId, fetch: F)
    where
        F: Fn(buzz_core::CommunityId, Vec<[u8; 32]>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = BatchResult> + Send,
    {
        struct RunningGuard<'a> {
            batcher: &'a VirtualGrantBatcher,
            community: buzz_core::CommunityId,
            armed: bool,
        }
        impl Drop for RunningGuard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let mut map = self
                    .batcher
                    .communities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Dropping the senders also wakes pending callers on task failure.
                map.remove(&self.community);
            }
        }

        let mut guard = RunningGuard {
            batcher: self,
            community,
            armed: true,
        };

        loop {
            let batch = {
                let mut map = self
                    .communities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(entry) = map.get_mut(&community) else {
                    guard.armed = false;
                    return;
                };
                entry.retain(|waiter| !waiter.tx.is_closed());
                if entry.is_empty() {
                    map.remove(&community);
                    guard.armed = false;
                    return;
                }
                std::mem::take(entry)
            };

            let mut seen = HashSet::with_capacity(batch.len());
            let mut keys = Vec::with_capacity(batch.len());
            for waiter in &batch {
                if seen.insert(waiter.grant.principal) {
                    keys.push(waiter.grant.principal);
                }
            }

            match fetch(community, keys).await {
                Ok(active) => {
                    for waiter in batch {
                        let current = active
                            .get(&waiter.grant.principal)
                            .is_some_and(|row| waiter.grant.matches(row));
                        let _ = waiter.tx.send(Ok(current));
                    }
                }
                Err(error) => {
                    self.warn_read_failed(&error);
                    for waiter in batch {
                        let _ = waiter.tx.send(Err(()));
                    }
                }
            }
        }
    }

    fn warn_read_failed(&self, error: &str) {
        let now = Instant::now();
        let should_log = {
            let mut last = self
                .last_error_log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match *last {
                Some(prev) if now.duration_since(prev) < ERROR_LOG_INTERVAL => false,
                _ => {
                    *last = Some(now);
                    true
                }
            }
        };
        if should_log {
            tracing::warn!(%error, "nip-fi virtual grant read failed");
        }
    }
}

/// Collect `first` plus any frames already queued in `audio_rx`, up to
/// `max_batch`. Calling this before a single fresh grant check shares one
/// authoritative read across every frame already waiting for this listener
/// without introducing any TTL or stale reuse.
pub(crate) fn drain_audio_batch(
    first: bytes::Bytes,
    audio_rx: &mut tokio::sync::mpsc::Receiver<bytes::Bytes>,
    max_batch: usize,
) -> Vec<bytes::Bytes> {
    let cap = max_batch.max(1);
    let mut batch = Vec::with_capacity(cap);
    batch.push(first);
    while batch.len() < cap {
        match audio_rx.try_recv() {
            Ok(next) => batch.push(next),
            Err(_) => break,
        }
    }
    batch
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::CommunityId;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    fn client(principal: [u8; 32], generation: i64) -> Grant {
        Grant {
            principal,
            generation,
            client: true,
        }
    }

    fn unowned(generation: i64) -> LiveGrant {
        LiveGrant {
            generation,
            has_owner: false,
        }
    }

    #[tokio::test]
    async fn shared_principal_keeps_delegated_and_client_verdicts_distinct() {
        let batcher = Arc::new(VirtualGrantBatcher::default());
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let principal = [7; 32];
        let signer = client(principal, 8);
        let delegated = Grant {
            client: false,
            ..signer
        };
        let fetch = move |_, keys: Vec<[u8; 32]>| async move {
            assert_eq!(keys, vec![principal]);
            Ok(HashMap::from([(
                principal,
                LiveGrant {
                    generation: 8,
                    has_owner: true,
                },
            )]))
        };
        let results = tokio::join!(
            batcher.check_with(community, signer, fetch),
            batcher.check_with(community, delegated, fetch),
        );
        assert_eq!(results, (Ok(false), Ok(true)));
    }

    /// `drain_audio_batch` collects all frames already queued in FIFO order up
    /// to `max_batch`, leaving remaining frames for the next batch.
    #[test]
    fn drain_audio_batch_preserves_order_and_caps_at_channel_capacity() {
        let (tx, mut rx) = mpsc::channel(16);
        for i in 0u8..10 {
            tx.try_send(bytes::Bytes::from(vec![i])).unwrap();
        }
        let first = rx.try_recv().unwrap();
        let batch = drain_audio_batch(first, &mut rx, crate::audio::room::AUDIO_CHANNEL_CAPACITY);
        assert_eq!(batch.len(), crate::audio::room::AUDIO_CHANNEL_CAPACITY);
        for (i, frame) in batch.iter().enumerate() {
            assert_eq!(frame.as_ref(), &[i as u8]);
        }
        let next = rx.try_recv().unwrap();
        let rest = drain_audio_batch(next, &mut rx, crate::audio::room::AUDIO_CHANNEL_CAPACITY);
        assert_eq!(rest.len(), 2);
        assert_eq!(rest[0].as_ref(), &[8]);
        assert_eq!(rest[1].as_ref(), &[9]);
    }

    /// Concurrent waiters arriving while a batch read is in flight coalesce
    /// into one deduplicated next read and NEVER reuse the in-flight query's
    /// result (zero TTL, strict per-frame freshness).
    /// Mutations: reusing an in-flight query's answer for a waiter that arrived
    /// after revocation returns `Ok(true)` instead of `Ok(false)` -> RED;
    /// skipping coalescing issues 4 queries instead of 2 -> RED.
    #[tokio::test]
    async fn virtual_grant_batcher_coalesces_without_stale_reuse() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let community = CommunityId::from_uuid(Uuid::from_u128(0xAA));
        let (a, b, d) = ([1u8; 32], [2u8; 32], [4u8; 32]);
        let store = Arc::new(std::sync::Mutex::new(HashMap::from([(a, 10i64), (b, 20)])));
        let batcher = Arc::new(VirtualGrantBatcher::default());
        let query_count = Arc::new(AtomicUsize::new(0));
        let key_counts = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));

        let first_started = Arc::new(tokio::sync::Notify::new());
        let release_first = Arc::new(tokio::sync::Notify::new());

        let make_fetch = || {
            let store = Arc::clone(&store);
            let query_count = Arc::clone(&query_count);
            let key_counts = Arc::clone(&key_counts);
            let first_started = Arc::clone(&first_started);
            let release_first = Arc::clone(&release_first);
            move |_community: CommunityId, keys: Vec<[u8; 32]>| {
                let store = Arc::clone(&store);
                let query_count = Arc::clone(&query_count);
                let key_counts = Arc::clone(&key_counts);
                let first_started = Arc::clone(&first_started);
                let release_first = Arc::clone(&release_first);
                async move {
                    let n = query_count.fetch_add(1, Ordering::SeqCst);
                    key_counts.lock().unwrap().push(keys.len());
                    let snapshot: HashMap<[u8; 32], LiveGrant> = {
                        let guard = store.lock().unwrap();
                        keys.iter()
                            .filter_map(|k| guard.get(k).map(|g| (*k, unowned(*g))))
                            .collect()
                    };
                    if n == 0 {
                        first_started.notify_one();
                        release_first.notified().await;
                    }
                    Ok(snapshot)
                }
            }
        };

        // Start query #1 for `a` (reads active {a: 10}, then pauses before returning).
        let b1 = Arc::clone(&batcher);
        let f1 = make_fetch();
        let h_a_before =
            tokio::spawn(async move { b1.check_with(community, client(a, 10), f1).await });
        tokio::time::timeout(Duration::from_secs(5), first_started.notified())
            .await
            .expect("first batch query did not start");

        // Revoke `a` while query #1 is still in flight, then queue four waiters:
        // - `a` post-revocation (must NOT receive query #1's stale `Ok(true)`)
        // - two waiters for `b` (same principal -> deduplicated into one key)
        // - `d` unlisted (must receive `Ok(false)`)
        store.lock().unwrap().remove(&a);
        // Poll each future once to enqueue it without relying on task scheduling.
        let enqueue = |key, generation| {
            Box::pin(batcher.check_with(community, client(key, generation), make_fetch()))
        };
        let mut pending = [
            enqueue(a, 10),
            enqueue(b, 20),
            enqueue(b, 20),
            enqueue(d, 30),
        ];
        for waiter in &mut pending {
            assert!(futures_util::poll!(waiter.as_mut()).is_pending());
        }
        let [h_a_after, h_b1, h_b2, h_d] = pending;
        release_first.notify_one();

        assert_eq!(h_a_before.await.unwrap(), Ok(true));
        assert_eq!(
            h_a_after.await,
            Ok(false),
            "post-revocation waiter must never reuse an in-flight read"
        );
        assert_eq!(h_b1.await, Ok(true));
        assert_eq!(h_b2.await, Ok(true));
        assert_eq!(h_d.await, Ok(false));

        assert_eq!(
            query_count.load(Ordering::SeqCst),
            2,
            "all four waiting checks must coalesce into one second query"
        );
        assert_eq!(
            *key_counts.lock().unwrap(),
            vec![1, 3],
            "second batch must deduplicate repeated principal `b` (4 waiters -> 3 keys)"
        );
        assert!(
            batcher.communities.lock().unwrap().is_empty(),
            "idle community entry must be reclaimed"
        );
    }

    /// Database errors fail closed for every waiter in the batch, subsequent
    /// batches recover cleanly, and cancelled waiters are pruned before
    /// issuing a database query.
    #[tokio::test]
    async fn virtual_grant_batcher_fails_closed_and_prunes_cancelled_waiters() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let community = CommunityId::from_uuid(Uuid::from_u128(0xBB));
        let key = [9u8; 32];
        let batcher = Arc::new(VirtualGrantBatcher::default());
        let fail = Arc::new(AtomicBool::new(true));
        let calls = Arc::new(AtomicUsize::new(0));

        let make_fetch = || {
            let fail = Arc::clone(&fail);
            let calls = Arc::clone(&calls);
            move |_c: CommunityId, keys: Vec<[u8; 32]>| {
                assert_eq!(keys, vec![key], "cancelled callers must be pruned");
                let fail = Arc::clone(&fail);
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    if fail.load(Ordering::SeqCst) {
                        Err("simulated db error".to_owned())
                    } else {
                        Ok(HashMap::from([(key, unowned(5))]))
                    }
                }
            }
        };

        // On the current-thread runtime the driver cannot run until we yield.
        let mut cancelled =
            Box::pin(batcher.check_with(community, client([8; 32], 4), make_fetch()));
        assert!(futures_util::poll!(cancelled.as_mut()).is_pending());
        drop(cancelled);
        assert_eq!(
            batcher
                .check_with(community, client(key, 5), make_fetch())
                .await,
            Err(())
        );
        fail.store(false, Ordering::SeqCst);
        assert_eq!(
            batcher
                .check_with(community, client(key, 5), make_fetch())
                .await,
            Ok(true)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(batcher.communities.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn audio_grant_batching_with_controlled_time() {
        simulate_forwarding(true).await;
    }

    /// Simulate forwarding only, with synchronized speaker bursts, a 20-slot
    /// semaphore and a fixed read delay. Latency runs from enqueue to grant
    /// decision per delivered frame. No sockets, ingress checks or real SQL.
    ///
    /// Run locally with:
    /// `cargo test --locked -p buzz-relay --lib nip_fi_virtual_trust::audio_batch::tests::audio_grant_batching_performance_harness -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "reproducible local performance measurement harness"]
    async fn audio_grant_batching_performance_harness() {
        simulate_forwarding(false).await;
    }

    async fn simulate_forwarding(controlled_time: bool) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Semaphore;
        use tokio::time::Instant;

        const PEERS: usize = 25;
        const POOL_CONNS: usize = 20;
        const FRAME_INTERVAL: Duration = Duration::from_millis(20);
        const TICKS: usize = 50; // 1.0 s at 50 fps

        struct RunMetrics {
            offered: usize,
            delivered: usize,
            dropped: usize,
            db_queries: usize,
            peak_pool_conns: usize,
            p50_us: u128,
            p95_us: u128,
        }

        async fn simulate(speakers: usize, rtt: Duration, batched: bool) -> RunMetrics {
            let community = CommunityId::from_uuid(Uuid::from_u128(0xCC));
            let principals: Vec<[u8; 32]> = (0..PEERS)
                .map(|i| {
                    let mut k = [0u8; 32];
                    k[0] = (i as u8).wrapping_add(1);
                    k
                })
                .collect();
            let active: Arc<HashMap<[u8; 32], i64>> = Arc::new(
                principals
                    .iter()
                    .enumerate()
                    .map(|(i, k)| (*k, (i as i64) + 1))
                    .collect(),
            );
            let pool = Arc::new(Semaphore::new(POOL_CONNS));
            let in_use = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let queries = Arc::new(AtomicUsize::new(0));
            let batcher = Arc::new(VirtualGrantBatcher::default());

            let (offered, delivered, dropped) = (
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
            );
            let latencies = Arc::new(std::sync::Mutex::new(Vec::<u128>::new()));

            let epoch = Instant::now();
            let mut listener_txs = Vec::with_capacity(PEERS);
            let mut listener_tasks = Vec::with_capacity(PEERS);
            for (idx, &principal) in principals.iter().enumerate() {
                let (tx, mut rx) =
                    mpsc::channel::<bytes::Bytes>(crate::audio::room::AUDIO_CHANNEL_CAPACITY);
                listener_txs.push(tx);
                let generation = (idx as i64) + 1;
                let active = Arc::clone(&active);
                let pool = Arc::clone(&pool);
                let in_use = Arc::clone(&in_use);
                let peak = Arc::clone(&peak);
                let queries = Arc::clone(&queries);
                let batcher = Arc::clone(&batcher);
                let delivered = Arc::clone(&delivered);
                let latencies = Arc::clone(&latencies);
                listener_tasks.push(tokio::spawn(async move {
                    while let Some(first) = rx.recv().await {
                        let batch = if batched {
                            drain_audio_batch(
                                first,
                                &mut rx,
                                crate::audio::room::AUDIO_CHANNEL_CAPACITY,
                            )
                        } else {
                            vec![first]
                        };
                        let ok = if batched {
                            let active = Arc::clone(&active);
                            let pool = Arc::clone(&pool);
                            let in_use = Arc::clone(&in_use);
                            let peak = Arc::clone(&peak);
                            let queries = Arc::clone(&queries);
                            batcher
                                .check_with(
                                    community,
                                    client(principal, generation),
                                    move |_c, keys| {
                                        let active = Arc::clone(&active);
                                        let pool = Arc::clone(&pool);
                                        let in_use = Arc::clone(&in_use);
                                        let peak = Arc::clone(&peak);
                                        let queries = Arc::clone(&queries);
                                        async move {
                                            let _permit = pool.acquire().await.unwrap();
                                            let cur = in_use.fetch_add(1, Ordering::SeqCst) + 1;
                                            peak.fetch_max(cur, Ordering::SeqCst);
                                            queries.fetch_add(1, Ordering::SeqCst);
                                            tokio::time::sleep(rtt).await;
                                            in_use.fetch_sub(1, Ordering::SeqCst);
                                            Ok(keys
                                                .into_iter()
                                                .filter_map(|k| {
                                                    active.get(&k).map(|g| (k, unowned(*g)))
                                                })
                                                .collect())
                                        }
                                    },
                                )
                                .await
                                .unwrap_or(false)
                        } else {
                            let _permit = pool.acquire().await.unwrap();
                            let cur = in_use.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(cur, Ordering::SeqCst);
                            queries.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(rtt).await;
                            in_use.fetch_sub(1, Ordering::SeqCst);
                            active.get(&principal) == Some(&generation)
                        };
                        let completed = epoch.elapsed().as_micros();
                        if ok {
                            delivered.fetch_add(batch.len(), Ordering::Relaxed);
                            latencies.lock().unwrap().extend(batch.iter().map(|frame| {
                                let queued =
                                    u128::from_le_bytes(frame.as_ref().try_into().unwrap());
                                completed - queued
                            }));
                        }
                    }
                }));
            }

            let mut ticker = tokio::time::interval(FRAME_INTERVAL);
            for _ in 0..TICKS {
                ticker.tick().await;
                let frame =
                    bytes::Bytes::copy_from_slice(&epoch.elapsed().as_micros().to_le_bytes());
                for speaker in 0..speakers {
                    for (listener, tx) in listener_txs.iter().enumerate() {
                        if listener == speaker {
                            continue;
                        }
                        offered.fetch_add(1, Ordering::Relaxed);
                        if tx.try_send(frame.clone()).is_err() {
                            dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            drop(listener_txs);
            for task in listener_tasks {
                task.await.unwrap();
            }

            let mut lats = latencies.lock().unwrap().clone();
            lats.sort_unstable();
            let pct = |p: usize| {
                if lats.is_empty() {
                    0
                } else {
                    lats[((lats.len() - 1) * p) / 100]
                }
            };
            RunMetrics {
                offered: offered.load(Ordering::Relaxed),
                delivered: delivered.load(Ordering::Relaxed),
                dropped: dropped.load(Ordering::Relaxed),
                db_queries: queries.load(Ordering::SeqCst),
                peak_pool_conns: peak.load(Ordering::SeqCst),
                p50_us: pct(50),
                p95_us: pct(95),
            }
        }

        println!(
            "
{:>8} {:>6} {:>9} {:>8} {:>8} {:>8} {:>8} {:>6} {:>8} {:>8}",
            "speakers",
            "rtt_ms",
            "mode",
            "offered",
            "deliv",
            "dropped",
            "queries",
            "pool",
            "p50_us",
            "p95_us"
        );
        for (speakers, rtt_ms) in [(1, 5u64), (3, 5), (25, 1), (25, 5)] {
            let rtt = Duration::from_millis(rtt_ms);
            let base = simulate(speakers, rtt, false).await;
            let opt = simulate(speakers, rtt, true).await;
            for (label, m) in [("unbatched", &base), ("batched", &opt)] {
                assert_eq!(m.offered, m.delivered + m.dropped);
                println!(
                    "{:>8} {:>6} {:>9} {:>8} {:>8} {:>8} {:>8} {:>6} {:>8} {:>8}",
                    speakers,
                    rtt_ms,
                    label,
                    m.offered,
                    m.delivered,
                    m.dropped,
                    m.db_queries,
                    m.peak_pool_conns,
                    m.p50_us,
                    m.p95_us
                );
            }
            assert!(
                opt.peak_pool_conns <= 1,
                "batched mode must hold at most 1 writer connection per community (got {})",
                opt.peak_pool_conns
            );
            // A real scheduler pause can cause a burst of catch-up ticks.
            // Only compare throughput thresholds under the controlled clock.
            if !controlled_time {
                continue;
            }
            assert!(
                opt.db_queries * 5 <= base.db_queries,
                "batched mode must cut DB queries by >=5x (base={}, opt={})",
                base.db_queries,
                opt.db_queries
            );
            if speakers <= 3 {
                assert_eq!(
                    opt.dropped, 0,
                    "batched mode must drop 0 frames for {speakers} speakers at {rtt_ms}ms RTT"
                );
            }
        }
    }

    /// `check_batch_with` enqueues all sockets for one community atomically so
    /// many sockets sharing a few principals execute one deduplicated SQL read
    /// while still evaluating Client vs Agent ownership per socket.
    #[tokio::test]
    async fn check_batch_coalesces_many_sockets_sharing_principals_into_one_query() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::from_u128(0xDD));
        let (owner_owned, owner_free, revoked) = ([1u8; 32], [2u8; 32], [3u8; 32]);
        let batcher = Arc::new(VirtualGrantBatcher::default());
        let queries = Arc::new(AtomicUsize::new(0));
        let key_counts = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));

        let grants = vec![
            Grant {
                principal: owner_owned,
                generation: 10,
                client: true,
            },
            Grant {
                principal: owner_owned,
                generation: 10,
                client: false,
            },
            Grant {
                principal: owner_owned,
                generation: 10,
                client: false,
            },
            Grant {
                principal: owner_free,
                generation: 20,
                client: true,
            },
            Grant {
                principal: owner_free,
                generation: 20,
                client: false,
            },
            Grant {
                principal: revoked,
                generation: 30,
                client: true,
            },
            Grant {
                principal: revoked,
                generation: 30,
                client: false,
            },
        ];

        let q = Arc::clone(&queries);
        let kc = Arc::clone(&key_counts);
        let results = batcher
            .check_batch_with(community, grants, move |_c, keys| {
                let q = Arc::clone(&q);
                let kc = Arc::clone(&kc);
                async move {
                    q.fetch_add(1, Ordering::SeqCst);
                    kc.lock().unwrap().push(keys.len());
                    Ok(HashMap::from([
                        (
                            owner_owned,
                            LiveGrant {
                                generation: 10,
                                has_owner: true,
                            },
                        ),
                        (
                            owner_free,
                            LiveGrant {
                                generation: 20,
                                has_owner: false,
                            },
                        ),
                    ]))
                }
            })
            .await;

        assert_eq!(
            results,
            vec![
                Ok(false),
                Ok(true),
                Ok(true),
                Ok(true),
                Ok(true),
                Ok(false),
                Ok(false),
            ]
        );
        assert_eq!(
            queries.load(Ordering::SeqCst),
            1,
            "one batched query for all 7 sockets"
        );
        assert_eq!(
            *key_counts.lock().unwrap(),
            vec![3],
            "deduplicated to 3 principals"
        );
    }
}
