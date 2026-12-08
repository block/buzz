//! Bounded per-process admission. Never evict an unexpired replay marker.
use super::{Store, StoreError};
use buzz_auth::DEFAULT_REPLAY_TTL_SECS;
use nostr::EventId;
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

struct Entry {
    expires: Instant,
    count: u64,
}
#[derive(Default)]
struct Window {
    values: HashMap<String, Entry>,
    expiry: VecDeque<(Instant, String)>,
}
impl Window {
    fn expire(&mut self, now: Instant) {
        while self
            .expiry
            .front()
            .is_some_and(|(expires, _)| *expires <= now)
        {
            if let Some((expires, key)) = self.expiry.pop_front() {
                if self
                    .values
                    .get(&key)
                    .is_some_and(|entry| entry.expires == expires)
                {
                    self.values.remove(&key);
                }
            }
        }
    }
    fn charge(
        &mut self,
        now: Instant,
        key: &str,
        limit: u64,
        ttl: Duration,
        capacity: usize,
    ) -> Result<bool, StoreError> {
        self.expire(now);
        if let Some(entry) = self.values.get_mut(key) {
            if entry.count >= limit {
                return Ok(false);
            }
            entry.count += 1;
            return Ok(true);
        }
        if self.values.len() >= capacity {
            return Err(StoreError);
        }
        let expires = now + ttl;
        self.values
            .insert(key.to_owned(), Entry { expires, count: 1 });
        self.expiry.push_back((expires, key.to_owned()));
        Ok(true)
    }
}
#[derive(Default)]
struct State {
    quotas: Window,
    replays: Window,
}

pub(crate) struct LocalStore {
    state: Mutex<State>,
    capacity: usize,
}
impl LocalStore {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(State::default()),
            capacity,
        }
    }
}
impl Store for LocalStore {
    async fn admit_request(
        &self,
        ip: &str,
        ip_limit: u64,
        global: &str,
        global_limit: u64,
    ) -> Result<bool, StoreError> {
        let mut state = self.state.lock().map_err(|_| StoreError)?;
        let now = Instant::now();
        let quotas = &mut state.quotas;
        quotas.expire(now);
        if quotas
            .values
            .get(ip)
            .is_some_and(|entry| entry.count >= ip_limit)
            || quotas
                .values
                .get(global)
                .is_some_and(|entry| entry.count >= global_limit)
        {
            return Ok(false);
        }
        let needed = usize::from(!quotas.values.contains_key(ip))
            + usize::from(!quotas.values.contains_key(global));
        if quotas.values.len() + needed > self.capacity {
            return Err(StoreError);
        }
        let ip_allowed =
            quotas.charge(now, ip, ip_limit, Duration::from_secs(60), self.capacity)?;
        let global_allowed = quotas.charge(
            now,
            global,
            global_limit,
            Duration::from_secs(60),
            self.capacity,
        )?;
        Ok(ip_allowed && global_allowed)
    }
    async fn charge(&self, key: &str, limit: u64) -> Result<bool, StoreError> {
        let mut state = self.state.lock().map_err(|_| StoreError)?;
        // Sample time under the lock: insertion/expiry order stays monotonic.
        state.quotas.charge(
            Instant::now(),
            key,
            limit,
            Duration::from_secs(60),
            self.capacity,
        )
    }
    async fn claim(&self, scope: &str, id: &EventId) -> Result<bool, StoreError> {
        let mut state = self.state.lock().map_err(|_| StoreError)?;
        let key = format!("{scope}:{}", id.to_hex());
        state.replays.charge(
            Instant::now(),
            &key,
            1,
            Duration::from_secs(DEFAULT_REPLAY_TTL_SECS),
            self.capacity,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_unexpired_cache_does_not_evict_or_rearm_a_claim() {
        let mut cache = Window::default();
        let now = Instant::now();
        let ttl = Duration::from_secs(DEFAULT_REPLAY_TTL_SECS);
        assert!(cache.charge(now, "first", 1, ttl, 1).unwrap());
        assert!(cache
            .charge(now + ttl - Duration::from_nanos(1), "other", 1, ttl, 1)
            .is_err());
        assert!(!cache
            .charge(now + ttl - Duration::from_nanos(1), "first", 1, ttl, 1)
            .unwrap());
        assert!(cache.charge(now + ttl, "other", 1, ttl, 1).unwrap());
    }
    #[tokio::test]
    async fn paired_quota_denials_change_neither_budget_nor_key_capacity() {
        let store = LocalStore::new(4);
        assert!(store.admit_request("ip-a", 1, "global", 2).await.unwrap());
        for _ in 0..5 {
            assert!(!store.admit_request("ip-a", 1, "global", 2).await.unwrap());
        }
        assert!(store.admit_request("ip-b", 1, "global", 2).await.unwrap());
        assert!(!store.admit_request("ip-c", 1, "global", 2).await.unwrap());
        let state = store.state.lock().unwrap();
        assert_eq!(state.quotas.values["global"].count, 2);
        assert!(!state.quotas.values.contains_key("ip-c"));
    }

    #[tokio::test]
    async fn local_claims_are_atomic_but_not_shared_with_another_process() {
        let store = LocalStore::new(10);
        let id = EventId::from_hex(&"11".repeat(32)).unwrap();
        let (a, b) = tokio::join!(store.claim("test", &id), store.claim("test", &id));
        assert_ne!(a.unwrap(), b.unwrap());
        assert!(LocalStore::new(10).claim("test", &id).await.unwrap());
    }
}
