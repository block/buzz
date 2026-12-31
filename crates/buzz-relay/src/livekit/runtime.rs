//! Periodic backstop. The distributed lease coordinates work, never authority.
use super::{Control, ControlError};
use crate::state::AppState;
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

/// Own the sweep for as long as the executable can accept huddle requests.
pub struct Runtime {
    shutdown: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Runtime {
    /// Probe before exposing the control, and spawn its owner before returning
    /// the shared state to any listener. A failed probe keeps mint gated and is
    /// retried with backoff, so eviction resumes once RoomService recovers. FI
    /// restoration remains independent: its unavailable state refuses
    /// admissions and invalidates old seats.
    pub async fn start(mut state: AppState) -> (Arc<AppState>, Option<Self>) {
        // This runtime owns the slot; never inherit one set through another clone.
        state.livekit = Default::default();
        let state = Arc::new(state);
        let Some(config) = state.config.livekit.clone() else {
            return (state, None);
        };
        probe(&state, &config).await;
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(own(state.clone(), config, shutdown.clone()));
        (
            state,
            Some(Self {
                shutdown,
                task: Some(task),
            }),
        )
    }

    /// Drain on both normal shutdown and listener failure. Bound the wait if a
    /// dependency ignores cancellation; the Redis lease expires independently.
    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        if let Some(mut task) = self.task.take() {
            if tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
                tracing::warn!("LiveKit sweep shutdown timed out");
            }
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Install the control only once its revocation probe passes.
async fn probe(state: &AppState, config: &super::LiveKitConfig) {
    match Control::connect(config.clone()).await {
        Ok(control) => {
            let _ = state.livekit.set(Arc::new(control));
        }
        Err(_) => tracing::warn!("LiveKit revocation probe failed; huddles unavailable, retrying"),
    }
}

/// Retry the probe until it passes, then run eviction until shutdown.
async fn own(state: Arc<AppState>, config: super::LiveKitConfig, shutdown: CancellationToken) {
    let mut delay = Duration::from_secs(1);
    let control = loop {
        if let Some(control) = state.livekit.get() {
            break control.clone();
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = async {
                tokio::time::sleep(delay).await;
                probe(&state, &config).await;
            } => {}
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    };
    control.run(state, shutdown).await;
}

const RENEW_LEASE: &str = "if redis.call('GET',KEYS[1]) == ARGV[1] then return redis.call('EXPIRE',KEYS[1],ARGV[2]) else return 0 end";
const RELEASE_LEASE: &str = "if redis.call('GET',KEYS[1]) == ARGV[1] then return redis.call('DEL',KEYS[1]) else return 0 end";

/// Least time between a triggered pass and the next. A pass reads authority for
/// every seat, and a busy deployment requests one several times a second.
const TRIGGER_GAP: Duration = Duration::from_secs(2);

impl Control {
    /// Run until shutdown, with bounded work and a fresh authority read each tick.
    /// Errors remain visible and are retried by the next independent sweep.
    pub async fn run(self: Arc<Self>, state: Arc<AppState>, shutdown: CancellationToken) {
        let tick = self.config.sweep_tick;
        // Stagger starts; don't add jitter to every tick and accumulate drift.
        let jitter = tick.mul_f64(rand::random::<f64>() * 0.1);
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + jitter, tick);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut next_trigger = tokio::time::Instant::now();
        loop {
            let triggered = tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = interval.tick() => false,
                // Wait first: a tick during the gap must not consume the request.
                _ = async {
                    tokio::time::sleep_until(next_trigger).await;
                    self.wake.notified().await;
                } => true,
            };
            let started = tokio::time::Instant::now();
            let result = if triggered {
                // A notification may arrive after another pod took its snapshot.
                // Do not discard it just because that pod holds the tick lease.
                tokio::select! { _ = shutdown.cancelled() => return, result = self.sweep(&state) => result }
            } else {
                self.coordinated_sweep(&state, &shutdown).await
            };
            if let Err(error) = result {
                tracing::warn!(%error, triggered, "LiveKit sweep failed; next tick will retry");
            }
            // Ticks don't move this: a short tick could postpone a request forever.
            if triggered {
                next_trigger = tokio::time::Instant::now() + TRIGGER_GAP;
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
        // Every pod mints, so every pod re-probes each pass, lease or not.
        // A failed probe gates mint; eviction still runs.
        let _ = self.reprobe().await;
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
mod postgres_tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn startup_exposes_only_probed_control_with_running_eviction() {
        let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap();
        let mut disabled = (*fixture).clone();
        Arc::make_mut(&mut disabled.config).livekit = None;
        let (disabled, runtime) = Runtime::start(disabled).await;
        assert!(disabled.livekit.get().is_none());
        assert!(runtime.is_none());

        // A seat that expired while no replica could reach RoomService.
        let mock = crate::livekit::test_support::Mock::start().await;
        let party = buzz_huddle_gate::Party {
            key: buzz_huddle_gate::Key::from_bytes([7; 32]),
            admission: 1,
            community: 1,
            owner: None,
            authorized: true,
            timed_out: false,
        };
        let room = buzz_huddle_gate::Room::Main {
            community: 1,
            huddle: 2,
        };
        let name = buzz_huddle_gate::room_name(
            "buzz-http-test",
            buzz_huddle_gate::Name::Main {
                community: 1,
                huddle: 2,
            },
        );
        let mut expired = crate::livekit::sweep_postgres_tests::participant(
            &mock,
            &party,
            &room,
            uuid::Uuid::new_v4(),
            vec![],
            true,
            (chrono::Utc::now().timestamp() + 10) as u64,
        );
        expired.attributes.insert(
            "buzz.deadline".into(),
            (chrono::Utc::now().timestamp() - 1).to_string(),
        );
        let identity = expired.identity.clone();
        mock.rooms
            .lock()
            .unwrap()
            .insert(name.clone(), vec![expired]);
        let evicted = || {
            mock.removed
                .lock()
                .unwrap()
                .iter()
                .any(|(r, who)| *r == name && *who == identity)
        };

        mock.fail_probes
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let mut outage = (*disabled).clone();
        Arc::make_mut(&mut outage.config).livekit = Some(mock.control.config.clone());
        let (outage, runtime) = Runtime::start(outage).await;
        assert!(
            outage.livekit.get().is_none(),
            "failed probe must not expose mint"
        );
        let runtime = runtime.expect("configured startup must own probe recovery");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!evicted(), "no eviction before a probe passes");

        // RoomService recovers: the same process exposes mint and evicts.
        mock.fail_probes
            .store(false, std::sync::atomic::Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !evicted() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("eviction must resume once the probe passes");
        assert!(
            outage.livekit.get().is_some(),
            "recovered probe exposes mint"
        );
        runtime.shutdown().await;
        mock.server.abort();
        let _ = mock.server.await;
    }

    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn running_control_refuses_mint_while_its_revocation_probe_fails() {
        let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap();
        let mock = crate::livekit::test_support::Mock::configured(
            crate::livekit::test_support::TestConfig {
                tick: Duration::from_secs(1),
                ..Default::default()
            },
        )
        .await;
        let mut state = (*fixture).clone();
        state.livekit = Arc::new(mock.control.clone().into());
        let state = Arc::new(state);
        let shutdown = CancellationToken::new();
        let worker = tokio::spawn(mock.control.clone().run(state, shutdown.clone()));
        let party = buzz_huddle_gate::Party {
            key: buzz_huddle_gate::Key::from_bytes([7; 32]),
            admission: 1,
            community: 1,
            owner: None,
            authorized: true,
            timed_out: false,
        };
        let room = buzz_huddle_gate::Room::Main {
            community: 1,
            huddle: 2,
        };
        let mints = || {
            let deadline = chrono::Utc::now().timestamp() as u64 + 10;
            match mock
                .control
                .mint(&[1; 32], &party, &room, deadline, Default::default())
            {
                Ok(_) => true,
                Err(ControlError::Unavailable) => false,
                Err(ControlError::Denied) => panic!("a passing seat was denied"),
            }
        };
        let until = |want: bool, why: &'static str| async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                while mints() != want {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect(why);
        };
        assert!(mints(), "a probed control mints");
        // Revocation stops being enforced while the process runs.
        mock.fail_probes
            .store(true, std::sync::atomic::Ordering::Relaxed);
        until(false, "a failing probe must stop mint").await;
        assert!(!mints(), "mint stays refused while the probe fails");
        mock.fail_probes
            .store(false, std::sync::atomic::Ordering::Relaxed);
        until(true, "a passing probe must restore mint").await;
        shutdown.cancel();
        worker.await.unwrap();
        mock.server.abort();
    }

    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn verified_webhook_wakes_worker_even_while_another_pod_holds_tick_lease() {
        let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap();
        let mock = crate::livekit::test_support::Mock::start().await;
        let mut state = (*fixture).clone();
        state.livekit = Arc::new(mock.control.clone().into());
        let state = Arc::new(state);
        let key = mock.control.lease_key();
        assert_eq!(
            acquire(&state.redis_pool, &key, "other-pod", 30).await,
            Ok(true)
        );
        mock.rooms.lock().unwrap().insert(
            "buzz-http-test:malformed".into(),
            vec![livekit_protocol::ParticipantInfo {
                identity: "invalid".into(),
                ..Default::default()
            }],
        );
        let shutdown = CancellationToken::new();
        let worker = tokio::spawn(mock.control.clone().run(state.clone(), shutdown.clone()));
        let body = r#"{"event":"participant_left","room":{"name":"buzz-http-test:malformed"}}"#;
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "authorization",
            crate::livekit::webhook_tests::sign(body, "test-secret")
                .parse()
                .unwrap(),
        );
        assert_eq!(
            crate::livekit::webhook::handle(
                axum::extract::State(state.clone()),
                headers,
                axum::body::Bytes::from_static(body.as_bytes())
            )
            .await
            .unwrap(),
            axum::http::StatusCode::NO_CONTENT
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if mock
                    .removed
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, id)| id == "invalid")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("notification must bypass the other pod's tick lease");
        // The same owned worker handles local and received authority-change hooks.
        let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4());
        for hook in [
            "membership",
            "restriction",
            "visibility",
            "deletion",
            "disconnect",
        ] {
            let who = format!("invalid-{hook}");
            mock.rooms.lock().unwrap().insert(
                "buzz-http-test:malformed".into(),
                vec![livekit_protocol::ParticipantInfo {
                    identity: who.clone(),
                    ..Default::default()
                }],
            );
            match hook {
                "membership" => {
                    state.invalidate_membership_local(community, uuid::Uuid::new_v4(), &[1; 32])
                }
                "restriction" => state.invalidate_restrictions_local(community),
                "visibility" => {
                    state.invalidate_channel_visibility_local(community, uuid::Uuid::new_v4())
                }
                "deletion" => state.invalidate_channel_deleted_local(community),
                "disconnect" => {
                    state.disconnect_pubkey_local(community, &[1; 32], "test", "test", false);
                }
                _ => unreachable!(),
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if mock
                        .removed
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(_, id)| id == &who)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("authority hook must request fresh eviction work");
        }
        shutdown.cancel();
        worker.await.unwrap();
        assert_eq!(
            lease_action(&state.redis_pool, RELEASE_LEASE, &key, "other-pod", 30).await,
            Ok(true)
        );
        mock.server.abort();
    }

    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_burst_of_requests_gets_one_more_pass_and_ticks_do_not_consume_it() {
        let fixture = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .unwrap();
        let mock = crate::livekit::test_support::Mock::configured(
            crate::livekit::test_support::TestConfig {
                // Several ticks per gap: `Notify` can hold a second request,
                // so one tick alone could not lose them all.
                tick: Duration::from_millis(200),
                ..Default::default()
            },
        )
        .await;
        let mut state = (*fixture).clone();
        state.livekit = Arc::new(mock.control.clone().into());
        let state = Arc::new(state);
        // Another pod holds the tick, so every pass here was requested.
        let key = mock.control.lease_key();
        assert_eq!(
            acquire(&state.redis_pool, &key, "other-pod", 30).await,
            Ok(true)
        );
        // The mock keeps this seat listed, so each pass removes it once.
        mock.rooms.lock().unwrap().insert(
            "buzz-http-test:malformed".into(),
            vec![livekit_protocol::ParticipantInfo {
                identity: "invalid".into(),
                ..Default::default()
            }],
        );
        let passes = || mock.removed.lock().unwrap().len();
        let reaches = |want: usize| async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                while passes() < want {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("a request must get its pass");
        };
        let shutdown = CancellationToken::new();
        let worker = tokio::spawn(mock.control.clone().run(state.clone(), shutdown.clone()));
        mock.control.request_sweep();
        reaches(1).await;
        for _ in 0..25 {
            mock.control.request_sweep();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(passes(), 1, "a burst must wait out the gap");
        reaches(2).await;
        tokio::time::sleep(TRIGGER_GAP + Duration::from_millis(500)).await;
        assert_eq!(passes(), 2, "a burst must share one pass");
        shutdown.cancel();
        worker.await.unwrap();
        assert_eq!(
            lease_action(&state.redis_pool, RELEASE_LEASE, &key, "other-pod", 30).await,
            Ok(true)
        );
        mock.server.abort();
    }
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
