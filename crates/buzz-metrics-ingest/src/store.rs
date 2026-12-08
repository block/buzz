//! Shared admission state: bounded-lifetime quotas and the workspace replay guard.
use std::future::Future;

use buzz_auth::{Nip98ReplayGuard, DEFAULT_REPLAY_TTL_SECS};
use buzz_pubsub::{RedisConnection, RedisNip98ReplayGuard};
use nostr::EventId;

mod local;
pub(crate) use local::LocalStore;

pub(crate) enum AdmissionStore {
    Local(LocalStore),
    Redis(RedisStore),
}
impl AdmissionStore {
    pub(crate) async fn configured(config: &crate::config::Config) -> Result<Self, StoreError> {
        if let Some(url) = &config.redis_url {
            let store = RedisStore::new(url)?;
            let _: String = redis::cmd("PING")
                .query_async(&mut store.connection.clone())
                .await
                .map_err(|_| StoreError)?;
            Ok(Self::Redis(store))
        } else {
            Ok(Self::Local(LocalStore::new(config.local_capacity)))
        }
    }
    pub(crate) fn mode(&self) -> &'static str {
        match self {
            Self::Local(_) => "local",
            Self::Redis(_) => "redis",
        }
    }
}
impl Store for AdmissionStore {
    async fn admit_request(
        &self,
        ip: &str,
        ip_limit: u64,
        global: &str,
        global_limit: u64,
    ) -> Result<bool, StoreError> {
        match self {
            Self::Local(store) => {
                store
                    .admit_request(ip, ip_limit, global, global_limit)
                    .await
            }
            Self::Redis(store) => {
                store
                    .admit_request(ip, ip_limit, global, global_limit)
                    .await
            }
        }
    }
    async fn charge(&self, key: &str, limit: u64) -> Result<bool, StoreError> {
        match self {
            Self::Local(store) => store.charge(key, limit).await,
            Self::Redis(store) => store.charge(key, limit).await,
        }
    }
    async fn claim(&self, scope: &str, id: &EventId) -> Result<bool, StoreError> {
        match self {
            Self::Local(store) => store.claim(scope, id).await,
            Self::Redis(store) => store.claim(scope, id).await,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("admission store unavailable")]
pub(crate) struct StoreError;

/// The external admission seam; tests use a deterministic shared store, not a
/// separate authentication path. Local mode is explicit; configured Redis never
/// falls back to local admission after an error.
pub(crate) trait Store: Send + Sync + 'static {
    /// Reserve IP and global quota together, or change neither counter.
    fn admit_request(
        &self,
        ip: &str,
        ip_limit: u64,
        global: &str,
        global_limit: u64,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send;
    fn charge(
        &self,
        key: &str,
        limit: u64,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send;
    fn claim(
        &self,
        scope: &str,
        id: &EventId,
    ) -> impl Future<Output = Result<bool, StoreError>> + Send;
}

pub(crate) struct RedisStore {
    connection: RedisConnection,
    replay: RedisNip98ReplayGuard,
}
impl RedisStore {
    pub(crate) fn new(url: &str) -> Result<Self, StoreError> {
        let connection = buzz_pubsub::redis_connection(url).map_err(|_| StoreError)?;
        let replay = RedisNip98ReplayGuard::new(connection.clone());
        Ok(Self { connection, replay })
    }
}

// One atomic operation; denial does not grow the counter. Global admission caps
// the number of identity/IP keys created per minute, and every key has an expiry.
const QUOTA: &str = r#"
local count = tonumber(redis.call('GET', KEYS[1]) or '0')
if redis.call('PTTL', KEYS[1]) < 0 and count > 0 then redis.call('EXPIRE', KEYS[1], 60) end
if count >= tonumber(ARGV[1]) then return 0 end
if count == 0 then redis.call('SET', KEYS[1], 1, 'EX', 60) else redis.call('INCR', KEYS[1]) end
return 1
"#;
// Check both counters before either mutation: an exhausted IP cannot drain the
// global budget, and a full global budget cannot create unbounded new IP keys.
const REQUEST_QUOTA: &str = r#"
local ip = tonumber(redis.call('GET', KEYS[1]) or '0')
local global = tonumber(redis.call('GET', KEYS[2]) or '0')
for i = 1, 2 do
    if redis.call('PTTL', KEYS[i]) == -1 then redis.call('EXPIRE', KEYS[i], 60) end
end
if ip >= tonumber(ARGV[1]) or global >= tonumber(ARGV[2]) then return 0 end
for i = 1, 2 do
    if redis.call('EXISTS', KEYS[i]) == 0 then redis.call('SET', KEYS[i], 1, 'EX', 60)
    else redis.call('INCR', KEYS[i]) end
end
return 1
"#;
impl Store for RedisStore {
    async fn admit_request(
        &self,
        ip: &str,
        ip_limit: u64,
        global: &str,
        global_limit: u64,
    ) -> Result<bool, StoreError> {
        let result: i64 = redis::Script::new(REQUEST_QUOTA)
            .key(ip)
            .key(global)
            .arg(ip_limit)
            .arg(global_limit)
            .invoke_async(&mut self.connection.clone())
            .await
            .map_err(|_| StoreError)?;
        match result {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err(StoreError),
        }
    }
    async fn charge(&self, key: &str, limit: u64) -> Result<bool, StoreError> {
        let mut connection = self.connection.clone();
        let result: i64 = redis::Script::new(QUOTA)
            .key(key)
            .arg(limit)
            .invoke_async(&mut connection)
            .await
            .map_err(|_| StoreError)?;
        match result {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err(StoreError),
        }
    }
    async fn claim(&self, scope: &str, id: &EventId) -> Result<bool, StoreError> {
        self.replay
            .try_mark_in_scope(scope, id, DEFAULT_REPLAY_TTL_SECS)
            .await
            .map_err(|_| StoreError)
    }
}

#[cfg(all(test, feature = "integration-tests"))]
mod redis_tests;

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::{
        collections::{HashMap, HashSet},
        sync::{Arc, Mutex},
    };
    #[derive(Clone, Default)]
    pub(crate) struct Memory {
        pub(crate) counts: Arc<Mutex<HashMap<String, u64>>>,
        pub(crate) claims: Arc<Mutex<HashSet<(String, EventId)>>>,
        pub(crate) unavailable: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Store for Memory {
        async fn admit_request(
            &self,
            ip: &str,
            ip_limit: u64,
            global: &str,
            global_limit: u64,
        ) -> Result<bool, StoreError> {
            if self.unavailable.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError);
            }
            let mut counts = self.counts.lock().map_err(|_| StoreError)?;
            if counts.get(ip).copied().unwrap_or_default() >= ip_limit
                || counts.get(global).copied().unwrap_or_default() >= global_limit
            {
                return Ok(false);
            }
            *counts.entry(ip.to_owned()).or_default() += 1;
            *counts.entry(global.to_owned()).or_default() += 1;
            Ok(true)
        }
        async fn charge(&self, key: &str, limit: u64) -> Result<bool, StoreError> {
            if self.unavailable.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError);
            }
            let mut counts = self.counts.lock().map_err(|_| StoreError)?;
            let count = counts.entry(key.to_owned()).or_default();
            if *count >= limit {
                return Ok(false);
            }
            *count += 1;
            Ok(true)
        }
        async fn claim(&self, scope: &str, id: &EventId) -> Result<bool, StoreError> {
            if self.unavailable.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(StoreError);
            }
            Ok(self
                .claims
                .lock()
                .map_err(|_| StoreError)?
                .insert((scope.to_owned(), *id)))
        }
    }
}
