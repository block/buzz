//! Share fresh virtual-grant reads among callers already waiting on this pod.
use super::Grant;
use buzz_db::nip_fi_virtual::LiveGrant;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Minimum interval between `warn!` logs when batched virtual grant reads fail,
/// preventing per-frame log storms during a database outage.
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(5);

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

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::CommunityId;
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
