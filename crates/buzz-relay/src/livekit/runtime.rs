//! Periodic backstop. The distributed lease coordinates work, never authority.
use super::{Control, ControlError};
use crate::state::AppState;
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

const RENEW_LEASE: &str = "if redis.call('GET',KEYS[1]) == ARGV[1] then return redis.call('EXPIRE',KEYS[1],ARGV[2]) else return 0 end";
const RELEASE_LEASE: &str = "if redis.call('GET',KEYS[1]) == ARGV[1] then return redis.call('DEL',KEYS[1]) else return 0 end";

impl Control {
    /// Run until shutdown, with bounded work and a fresh authority read each tick.
    /// Errors remain visible and are retried by the next independent sweep.
    pub async fn run(self: Arc<Self>, state: Arc<AppState>, shutdown: CancellationToken) {
        let tick = self.config.sweep_tick;
        // Stagger starts; don't add jitter to every tick and accumulate drift.
        let jitter = tick.mul_f64(rand::random::<f64>() * 0.1);
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + jitter, tick);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = interval.tick() => {}
            }
            let started = tokio::time::Instant::now();
            let result = self.coordinated_sweep(&state, &shutdown).await;
            if result.is_err() {
                tracing::warn!("LiveKit sweep failed; next tick will retry");
            }
            if started.elapsed() >= tick {
                tracing::warn!(
                    elapsed_ms = started.elapsed().as_millis(),
                    "LiveKit sweep exceeded its tick budget"
                );
            }
        }
    }

    fn lease_key(&self) -> String {
        use sha2::{Digest, Sha256};
        let namespace = format!("{}\n{}", self.config.api_url, self.config.prefix);
        format!(
            "buzz:livekit:sweep:{}",
            hex::encode(Sha256::digest(namespace.as_bytes()))
        )
    }

    async fn coordinated_sweep(
        &self,
        state: &AppState,
        shutdown: &CancellationToken,
    ) -> Result<(), ControlError> {
        let key = self.lease_key();
        let token = uuid::Uuid::new_v4().to_string();
        let ttl = self.config.sweep_tick.as_secs().max(1);
        match acquire(&state.redis_pool, &key, &token, ttl).await {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            // Redis is an optimization, not the eviction authority. A broken
            // coordinator must not prevent every pod from enforcing deadlines.
            Err(_) => {
                tokio::select! { _ = shutdown.cancelled() => {}, _ = self.sweep(state) => {} }
                return Err(ControlError::Unavailable);
            }
        }
        let work = self.sweep(state);
        tokio::pin!(work);
        let mut heartbeat = tokio::time::interval(Duration::from_millis((ttl * 1000 / 3).max(100)));
        heartbeat.tick().await;
        let result = loop {
            tokio::select! {
                result = &mut work => break result,
                _ = shutdown.cancelled() => break Ok(()),
                _ = heartbeat.tick() => {
                    if lease_action(&state.redis_pool, RENEW_LEASE, &key, &token, ttl).await != Ok(true) {
                        // Another worker may take over. Finish idempotent removal
                        // attempts, but retain the coordination failure.
                        tokio::select! { _ = shutdown.cancelled() => {}, _ = work => {} }
                        break Err(ControlError::Unavailable);
                    }
                }
            }
        };
        let released = lease_action(&state.redis_pool, RELEASE_LEASE, &key, &token, ttl).await;
        if released != Ok(true) {
            return Err(ControlError::Unavailable);
        }
        result
    }
}

async fn acquire(
    pool: &buzz_pubsub::RedisConnection,
    key: &str,
    token: &str,
    ttl: u64,
) -> Result<bool, ()> {
    let result: Option<String> = redis::cmd("SET")
        .arg(key)
        .arg(token)
        .arg("NX")
        .arg("EX")
        .arg(ttl)
        .query_async(&mut pool.clone())
        .await
        .map_err(|_| ())?;
    match result.as_deref() {
        Some("OK") => Ok(true),
        None => Ok(false),
        _ => Err(()),
    }
}
async fn lease_action(
    pool: &buzz_pubsub::RedisConnection,
    script: &str,
    key: &str,
    token: &str,
    ttl: u64,
) -> Result<bool, ()> {
    let result: i64 = redis::cmd("EVAL")
        .arg(script)
        .arg(1)
        .arg(key)
        .arg(token)
        .arg(ttl)
        .query_async(&mut pool.clone())
        .await
        .map_err(|_| ())?;
    Ok(result == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires Redis"]
    async fn lease_is_exclusive_and_only_its_holder_can_release() {
        let pool = buzz_pubsub::redis_connection("redis://127.0.0.1:6379").unwrap();
        let key = format!("buzz:livekit:test:{}", uuid::Uuid::new_v4());
        assert_eq!(acquire(&pool, &key, "a", 5).await, Ok(true));
        assert_eq!(acquire(&pool, &key, "b", 5).await, Ok(false));
        assert_eq!(
            lease_action(&pool, RELEASE_LEASE, &key, "b", 5).await,
            Ok(false)
        );
        assert_eq!(
            lease_action(&pool, RENEW_LEASE, &key, "a", 5).await,
            Ok(true)
        );
        assert_eq!(
            lease_action(&pool, RELEASE_LEASE, &key, "a", 5).await,
            Ok(true)
        );
        assert_eq!(acquire(&pool, &key, "b", 5).await, Ok(true));
        assert_eq!(
            lease_action(&pool, RELEASE_LEASE, &key, "b", 5).await,
            Ok(true)
        );
    }
}
