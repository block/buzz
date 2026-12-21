//! Deployment-global operator-listener mention matching and notification delivery.

use buzz_db::Scope;
use std::{collections::HashMap, sync::Arc, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use futures_util::future::join_all;
use serde::Serialize;
use tracing::{error, warn};
use uuid::Uuid;

use crate::{handlers::req::event_visible_to_reader, nip98::nip98_header, state::AppState};

use reqwest::StatusCode;

const CLAIM_SECS: i64 = 30;
const DELIVERY_BATCH_LIMIT: i64 = 10;
const IDLE_POLL_FLOOR: Duration = Duration::from_millis(250);
const IDLE_POLL_CEILING: Duration = Duration::from_secs(2);
const OUTBOX_REAP_INTERVAL: Duration = Duration::from_secs(5 * 60);
const REGISTRATION_REAP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Notification sent to the configured operator-listener endpoint.
///
/// Version 2 adds the full signed `event` to version 1's metadata.
#[derive(Debug, Serialize)]
struct MentionNotification<'a> {
    v: u8,
    pubkey: String,
    community_host: String,
    event_id: String,
    event_kind: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_root_event_id: Option<String>,
    event_created_at: i64,
    event: &'a nostr::Event,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerIteration {
    Worked,
    Idle,
    Failed,
}

/// Reap stale deliveries every five minutes and expired registrations daily.
pub async fn run_reaper(state: Arc<AppState>) {
    tokio::join!(
        async {
            loop {
                if let Err(error) = state
                    .db
                    .delete_expired_operator_listener_pubkeys(Scope::Fleet)
                    .await
                {
                    warn!(%error, "operator-listener registration cleanup failed");
                }
                if let Err(error) = state.db.reap_operator_listener_threads().await {
                    warn!(%error, "operator-listener thread cleanup failed");
                }
                tokio::time::sleep(REGISTRATION_REAP_INTERVAL).await;
            }
        },
        async {
            loop {
                if let Err(error) = state
                    .db
                    .reap_operator_listener_deliveries(Scope::Fleet)
                    .await
                {
                    warn!(%error, "operator-listener outbox reap failed");
                }
                tokio::time::sleep(OUTBOX_REAP_INTERVAL).await;
            }
        }
    );
}

/// Continuously deliver operator-listener notification rows with bounded concurrency and retries.
pub async fn run_delivery_worker(state: Arc<AppState>) {
    let http = match build_delivery_http_client(state.config.operator_listener_timeout) {
        Ok(http) => http,
        Err(error) => {
            error!(%error, "operator-listener HTTP client initialization failed");
            return;
        }
    };
    let mut idle_delay = IDLE_POLL_FLOOR;
    loop {
        match run_delivery_once(&state, &http).await {
            WorkerIteration::Worked => idle_delay = IDLE_POLL_FLOOR,
            WorkerIteration::Idle => {
                tokio::time::sleep(idle_delay).await;
                idle_delay = (idle_delay * 2).min(IDLE_POLL_CEILING);
            }
            WorkerIteration::Failed => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }
}

fn build_delivery_http_client(timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
    buzz_core::http::client_builder().timeout(timeout).build()
}

async fn run_delivery_once(state: &AppState, http: &reqwest::Client) -> WorkerIteration {
    let transport = ReqwestDeliveryTransport { http };
    run_delivery_once_with_transport(state, &transport).await
}

#[async_trait::async_trait]
trait DeliveryTransport: Sync {
    async fn post(
        &self,
        url: &url::Url,
        authorization: &str,
        body: Vec<u8>,
    ) -> Result<StatusCode, String>;
}

#[async_trait::async_trait]
trait DeliveryStore: Sync {
    async fn load(
        &self,
        delivery: &buzz_db::operator_listener::ClaimedDelivery,
    ) -> Result<Option<buzz_core::StoredEvent>, String>;
    async fn release(&self, id: Uuid, claim_id: Uuid, next: DateTime<Utc>) -> Result<bool, String>;
    async fn complete(&self, id: Uuid, claim_id: Uuid) -> Result<bool, String>;
    async fn retry(&self, id: Uuid, claim_id: Uuid, next: DateTime<Utc>) -> Result<bool, String>;
    async fn fail(&self, id: Uuid, claim_id: Uuid) -> Result<bool, String>;
}

struct DbDeliveryStore<'a> {
    db: &'a buzz_db::Db,
    admission: buzz_db::operator_listener::DeliveryAdmission,
}

#[async_trait::async_trait]
impl DeliveryStore for DbDeliveryStore<'_> {
    async fn load(
        &self,
        delivery: &buzz_db::operator_listener::ClaimedDelivery,
    ) -> Result<Option<buzz_core::StoredEvent>, String> {
        self.db
            .load_operator_listener_delivery_event(Scope::Fleet, delivery, self.admission)
            .await
            .map_err(|error| error.to_string())
    }

    async fn release(&self, id: Uuid, claim_id: Uuid, next: DateTime<Utc>) -> Result<bool, String> {
        self.db
            .release_operator_listener_delivery(Scope::Fleet, id, claim_id, next)
            .await
            .map_err(|error| error.to_string())
    }

    async fn complete(&self, id: Uuid, claim_id: Uuid) -> Result<bool, String> {
        self.db
            .complete_operator_listener_delivery(Scope::Fleet, id, claim_id)
            .await
            .map_err(|error| error.to_string())
    }

    async fn retry(&self, id: Uuid, claim_id: Uuid, next: DateTime<Utc>) -> Result<bool, String> {
        self.db
            .retry_operator_listener_delivery(Scope::Fleet, id, claim_id, next)
            .await
            .map_err(|error| error.to_string())
    }

    async fn fail(&self, id: Uuid, claim_id: Uuid) -> Result<bool, String> {
        self.db
            .fail_operator_listener_delivery(Scope::Fleet, id, claim_id)
            .await
            .map_err(|error| error.to_string())
    }
}

struct ReqwestDeliveryTransport<'a> {
    http: &'a reqwest::Client,
}

#[async_trait::async_trait]
impl DeliveryTransport for ReqwestDeliveryTransport<'_> {
    async fn post(
        &self,
        url: &url::Url,
        authorization: &str,
        body: Vec<u8>,
    ) -> Result<StatusCode, String> {
        self.http
            .post(url.clone())
            .header("Authorization", authorization)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map(|response| response.status())
            .map_err(|error| error.to_string())
    }
}

async fn run_delivery_once_with_transport<T: DeliveryTransport>(
    state: &AppState,
    transport: &T,
) -> WorkerIteration {
    let claimed = match state
        .db
        .claim_operator_listener_deliveries(
            Scope::Fleet,
            DELIVERY_BATCH_LIMIT,
            Utc::now() + TimeDelta::seconds(CLAIM_SECS),
        )
        .await
    {
        Ok(claimed) => claimed,
        Err(error) => {
            error!(%error, "operator-listener delivery claim failed");
            return WorkerIteration::Failed;
        }
    };
    if claimed.is_empty() {
        return WorkerIteration::Idle;
    }
    let store = DbDeliveryStore {
        db: &state.db,
        admission: buzz_db::operator_listener::DeliveryAdmission {
            require_membership: state.config.require_relay_membership,
            allow_owner_membership: state.config.allow_nip_oa_auth,
            require_allowlist: state.config.pubkey_allowlist_enabled,
        },
    };
    join_all(claimed.into_iter().map(|delivery| {
        deliver_one(
            &state.config.operator_listener_delivery_urls,
            &state.relay_keypair,
            &store,
            transport,
            delivery,
        )
    }))
    .await;
    WorkerIteration::Worked
}

async fn deliver_one<T: DeliveryTransport, S: DeliveryStore>(
    routes: &HashMap<String, url::Url>,
    relay_keypair: &nostr::Keys,
    store: &S,
    transport: &T,
    delivery: buzz_db::operator_listener::ClaimedDelivery,
) {
    let listener_hex = hex::encode(&delivery.listener_pubkey);
    let Some(url) = routes.get(&listener_hex) else {
        warn!(
            delivery=%delivery.id,
            listener=%listener_hex,
            "operator-listener delivery has no route on this pod; releasing claim"
        );
        if let Err(error) = store
            .release(
                delivery.id,
                delivery.claim_id,
                Utc::now() + TimeDelta::seconds(CLAIM_SECS),
            )
            .await
        {
            error!(%error, delivery=%delivery.id, "failed to release unroutable operator-listener delivery");
        }
        metrics::counter!("buzz_operator_listener_deliveries_total", "outcome" => "unroutable")
            .increment(1);
        return;
    };
    let stored = match store.load(&delivery).await {
        Ok(Some(stored)) if event_visible_to_reader(&stored.event, &delivery.target_pubkey) => {
            stored
        }
        // Retry rather than drop: a mention can commit just before the
        // target is added to the channel. Once retries run out the target
        // still cannot read the event, so the relay was right not to deliver
        // it; count that apart from delivery failures.
        Ok(_) => {
            retry_or_fail(
                store,
                &delivery,
                "target cannot read event".to_owned(),
                OUTCOME_NOT_VISIBLE,
            )
            .await;
            return;
        }
        Err(error) => {
            retry_or_fail(
                store,
                &delivery,
                format!("event load failed: {error}"),
                OUTCOME_FAILED,
            )
            .await;
            return;
        }
    };
    let body = match serde_json::to_vec(&MentionNotification {
        v: 2,
        pubkey: hex::encode(&delivery.target_pubkey),
        community_host: delivery.community_host.clone(),
        event_id: hex::encode(&delivery.event_id),
        event_kind: delivery.event_kind,
        thread_root_event_id: delivery.thread_root_event_id.as_ref().map(hex::encode),
        event_created_at: delivery.event_created_at.timestamp(),
        event: &stored.event,
    }) {
        Ok(body) => body,
        Err(error) => {
            fail_permanently(
                store,
                &delivery,
                &format!("notification encoding failed: {error}"),
                OUTCOME_FAILED,
            )
            .await;
            return;
        }
    };
    let auth = match nip98_header(relay_keypair, url.as_str(), &body) {
        Ok(auth) => auth,
        Err(error) => {
            fail_permanently(
                store,
                &delivery,
                &format!("notification auth failed: {error}"),
                OUTCOME_FAILED,
            )
            .await;
            return;
        }
    };
    let response = transport.post(url, &auth, body).await;
    match response {
        Ok(status) if status.is_success() => {
            match store.complete(delivery.id, delivery.claim_id).await {
                Ok(true) => {}
                Ok(false) => warn!(
                    delivery=%delivery.id,
                    "operator-listener delivery completion lost its claim"
                ),
                Err(error) => error!(
                    delivery=%delivery.id,
                    %error,
                    "failed to persist operator-listener delivery completion"
                ),
            }
            metrics::counter!("buzz_operator_listener_deliveries_total", "outcome" => "accepted")
                .increment(1);
        }
        Ok(status)
            if status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error() =>
        {
            retry_or_fail(store, &delivery, format!("HTTP {status}"), OUTCOME_FAILED).await
        }
        Ok(status) => {
            fail_permanently(store, &delivery, &format!("HTTP {status}"), OUTCOME_FAILED).await;
        }
        Err(error) => retry_or_fail(store, &delivery, error.to_string(), OUTCOME_FAILED).await,
    }
}

/// Terminal outcome for a delivery the relay or the listener could not complete.
const OUTCOME_FAILED: &str = "failed";
/// Terminal outcome for a delivery whose target still could not read the event
/// after every retry, so the relay correctly withheld it.
const OUTCOME_NOT_VISIBLE: &str = "not_visible";

async fn fail_permanently<S: DeliveryStore>(
    store: &S,
    delivery: &buzz_db::operator_listener::ClaimedDelivery,
    reason: &str,
    outcome: &'static str,
) {
    error!(
        delivery=%delivery.id,
        event=%hex::encode(&delivery.event_id),
        target=%hex::encode(&delivery.target_pubkey),
        %reason,
        "operator-listener delivery failed permanently"
    );
    if let Err(error) = store.fail(delivery.id, delivery.claim_id).await {
        error!(delivery=%delivery.id, %error, "failed to delete terminal operator-listener delivery");
    }
    metrics::counter!("buzz_operator_listener_deliveries_total", "outcome" => outcome).increment(1);
}

async fn retry_or_fail<S: DeliveryStore>(
    store: &S,
    delivery: &buzz_db::operator_listener::ClaimedDelivery,
    reason: String,
    exhausted_outcome: &'static str,
) {
    if delivery.attempt >= buzz_db::operator_listener::MAX_DELIVERY_ATTEMPTS {
        fail_permanently(
            store,
            delivery,
            &format!("retries exhausted: {reason}"),
            exhausted_outcome,
        )
        .await;
        return;
    }
    let delay = 2_i64.pow((delivery.attempt - 1).clamp(0, 7) as u32);
    warn!(
        delivery=%delivery.id,
        attempt=delivery.attempt,
        retry_in_seconds=delay,
        %reason,
        "operator-listener delivery failed; retrying"
    );
    if let Err(error) = store
        .retry(
            delivery.id,
            delivery.claim_id,
            Utc::now() + TimeDelta::seconds(delay),
        )
        .await
    {
        error!(delivery=%delivery.id, %error, "failed to persist operator-listener retry");
    }
    metrics::counter!("buzz_operator_listener_deliveries_total", "outcome" => "retry").increment(1);
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
    };

    use super::*;
    use buzz_core::tenant::CommunityId;
    use nostr::{EventBuilder, Keys, Kind};

    #[test]
    fn reapers_use_their_expected_intervals() {
        assert_eq!(OUTBOX_REAP_INTERVAL, Duration::from_secs(5 * 60));
        assert_eq!(
            REGISTRATION_REAP_INTERVAL,
            Duration::from_secs(24 * 60 * 60)
        );
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum StoreCall {
        Release(Uuid, Uuid, DateTime<Utc>),
        Complete(Uuid, Uuid),
        Retry(Uuid, Uuid, DateTime<Utc>),
        Fail(Uuid, Uuid),
    }

    struct MockStore {
        calls: Mutex<Vec<StoreCall>>,
        loaded: Result<Option<buzz_core::StoredEvent>, String>,
    }

    impl Default for MockStore {
        fn default() -> Self {
            Self::loading(Ok(Some(stored_event(Kind::Custom(9)))))
        }
    }

    impl MockStore {
        fn loading(loaded: Result<Option<buzz_core::StoredEvent>, String>) -> Self {
            Self {
                calls: Mutex::default(),
                loaded,
            }
        }

        fn calls(&self) -> Vec<StoreCall> {
            self.calls.lock().expect("store calls lock").clone()
        }
    }

    fn stored_event(kind: Kind) -> buzz_core::StoredEvent {
        let event = EventBuilder::new(kind, "hello agent")
            .sign_with_keys(&Keys::generate())
            .expect("sign test event");
        buzz_core::StoredEvent::new(event, None)
    }

    #[async_trait::async_trait]
    impl DeliveryStore for MockStore {
        async fn load(
            &self,
            _delivery: &buzz_db::operator_listener::ClaimedDelivery,
        ) -> Result<Option<buzz_core::StoredEvent>, String> {
            self.loaded.clone()
        }

        async fn release(
            &self,
            id: Uuid,
            claim_id: Uuid,
            next: DateTime<Utc>,
        ) -> Result<bool, String> {
            self.calls
                .lock()
                .expect("store calls lock")
                .push(StoreCall::Release(id, claim_id, next));
            Ok(true)
        }

        async fn complete(&self, id: Uuid, claim_id: Uuid) -> Result<bool, String> {
            self.calls
                .lock()
                .expect("store calls lock")
                .push(StoreCall::Complete(id, claim_id));
            Ok(true)
        }

        async fn retry(
            &self,
            id: Uuid,
            claim_id: Uuid,
            next: DateTime<Utc>,
        ) -> Result<bool, String> {
            self.calls
                .lock()
                .expect("store calls lock")
                .push(StoreCall::Retry(id, claim_id, next));
            Ok(true)
        }

        async fn fail(&self, id: Uuid, claim_id: Uuid) -> Result<bool, String> {
            self.calls
                .lock()
                .expect("store calls lock")
                .push(StoreCall::Fail(id, claim_id));
            Ok(true)
        }
    }

    struct SentRequest {
        url: url::Url,
        authorization: String,
        body: Vec<u8>,
    }

    struct MockTransport {
        response: Mutex<Option<Result<StatusCode, String>>>,
        request: Mutex<Option<SentRequest>>,
        request_count: Mutex<usize>,
    }

    impl MockTransport {
        fn new(response: Result<StatusCode, String>) -> Self {
            Self {
                response: Mutex::new(Some(response)),
                request: Mutex::new(None),
                request_count: Mutex::new(0),
            }
        }

        fn take_request(&self) -> Option<SentRequest> {
            self.request.lock().expect("transport request lock").take()
        }

        fn request_count(&self) -> usize {
            *self
                .request_count
                .lock()
                .expect("transport request count lock")
        }
    }

    #[async_trait::async_trait]
    impl DeliveryTransport for MockTransport {
        async fn post(
            &self,
            url: &url::Url,
            authorization: &str,
            body: Vec<u8>,
        ) -> Result<StatusCode, String> {
            *self
                .request_count
                .lock()
                .expect("transport request count lock") += 1;
            *self.request.lock().expect("transport request lock") = Some(SentRequest {
                url: url.clone(),
                authorization: authorization.to_owned(),
                body,
            });
            self.response
                .lock()
                .expect("transport response lock")
                .take()
                .expect("delivery should make one request")
        }
    }

    fn delivery_fixture(
        attempt: i32,
    ) -> (
        HashMap<String, url::Url>,
        Keys,
        buzz_db::operator_listener::ClaimedDelivery,
    ) {
        let listener = Keys::generate();
        let listener_pubkey = listener.public_key().to_bytes().to_vec();
        let route = url::Url::parse("https://listener.example/mentions").expect("test URL");
        let routes = HashMap::from([(hex::encode(&listener_pubkey), route)]);
        (
            routes,
            Keys::generate(),
            buzz_db::operator_listener::ClaimedDelivery {
                id: Uuid::new_v4(),
                claim_id: Uuid::new_v4(),
                listener_pubkey,
                target_pubkey: vec![0x11; 32],
                community: CommunityId::from_uuid(Uuid::new_v4()),
                community_host: "community.example".to_owned(),
                event_id: vec![0x22; 32],
                event_kind: 9,
                thread_root_event_id: None,
                registration_generation: None,
                event_created_at: DateTime::from_timestamp(1_700_000_000, 0)
                    .expect("test timestamp"),
                attempt,
            },
        )
    }

    #[tokio::test]
    async fn unroutable_delivery_releases_claim_without_http_request() {
        let (_, relay_keypair, delivery) = delivery_fixture(1);
        let store = MockStore::default();
        let transport = MockTransport::new(Ok(StatusCode::NO_CONTENT));
        let before = Utc::now() + TimeDelta::seconds(CLAIM_SECS);

        deliver_one(
            &HashMap::new(),
            &relay_keypair,
            &store,
            &transport,
            delivery.clone(),
        )
        .await;

        let after = Utc::now() + TimeDelta::seconds(CLAIM_SECS);
        assert!(transport.take_request().is_none());
        let calls = store.calls();
        assert_eq!(calls.len(), 1);
        match &calls[0] {
            StoreCall::Release(id, claim_id, next) => {
                assert_eq!(*id, delivery.id);
                assert_eq!(*claim_id, delivery.claim_id);
                assert!((before..=after).contains(next));
            }
            call => panic!("expected claim release, got {call:?}"),
        }
    }

    #[tokio::test]
    async fn successful_delivery_posts_payload_and_completes_claim() {
        let (routes, relay_keypair, delivery) = delivery_fixture(1);
        let loaded = stored_event(Kind::Custom(9));
        let expected = loaded.event.clone();
        let store = MockStore::loading(Ok(Some(loaded)));
        let transport = MockTransport::new(Ok(StatusCode::NO_CONTENT));

        deliver_one(
            &routes,
            &relay_keypair,
            &store,
            &transport,
            delivery.clone(),
        )
        .await;

        let request = transport.take_request().expect("delivery request");
        assert_eq!(request.url, routes[&hex::encode(&delivery.listener_pubkey)]);
        assert!(request.authorization.starts_with("Nostr "));
        let body: serde_json::Value = serde_json::from_slice(&request.body).expect("JSON body");
        assert_eq!(body["v"], 2);
        assert_eq!(body["pubkey"], hex::encode(&delivery.target_pubkey));
        assert_eq!(body["community_host"], delivery.community_host);
        assert_eq!(body["event_id"], hex::encode(&delivery.event_id));
        assert_eq!(body["event_kind"], delivery.event_kind);
        assert_eq!(
            body["event_created_at"],
            delivery.event_created_at.timestamp()
        );
        let event: nostr::Event =
            serde_json::from_value(body["event"].clone()).expect("signed event in body");
        assert_eq!(event, expected);
        event
            .verify()
            .expect("delivered event keeps a valid signature");
        assert_eq!(
            store.calls(),
            [StoreCall::Complete(delivery.id, delivery.claim_id)]
        );
    }

    /// Runs `body` on its own runtime and returns each delivery outcome it
    /// counted, sorted.
    fn delivery_outcomes(body: impl std::future::Future<Output = ()>) -> Vec<(String, u64)> {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        metrics::with_local_recorder(&recorder, || rt.block_on(body));
        let mut outcomes: Vec<_> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == "buzz_operator_listener_deliveries_total")
            .map(|(key, _, _, value)| {
                let outcome = key
                    .key()
                    .labels()
                    .find(|label| label.key() == "outcome")
                    .map(|label| label.value().to_owned())
                    .expect("outcome label");
                let DebugValue::Counter(count) = value else {
                    panic!("{outcome}: expected a counter, got {value:?}");
                };
                (outcome, count)
            })
            .collect();
        outcomes.sort();
        outcomes
    }

    #[test]
    fn unreadable_event_retries_then_counts_not_visible_without_http_request() {
        // Author-only kinds pass the database check but not the reader check.
        for loaded in [None, Some(stored_event(Kind::Custom(30300)))] {
            for (attempt, expect_retry) in [
                (1, true),
                (buzz_db::operator_listener::MAX_DELIVERY_ATTEMPTS, false),
            ] {
                let (routes, relay_keypair, delivery) = delivery_fixture(attempt);
                let store = MockStore::loading(Ok(loaded.clone()));
                let transport = MockTransport::new(Ok(StatusCode::NO_CONTENT));

                let outcomes = delivery_outcomes(deliver_one(
                    &routes,
                    &relay_keypair,
                    &store,
                    &transport,
                    delivery.clone(),
                ));

                let expected = if expect_retry { "retry" } else { "not_visible" };
                assert_eq!(outcomes, [(expected.to_owned(), 1)], "attempt {attempt}");
                assert_eq!(transport.request_count(), 0);
                match store.calls().as_slice() {
                    [StoreCall::Retry(id, claim_id, _)] if expect_retry => {
                        assert_eq!((*id, *claim_id), (delivery.id, delivery.claim_id));
                    }
                    [StoreCall::Fail(id, claim_id)] if !expect_retry => {
                        assert_eq!((*id, *claim_id), (delivery.id, delivery.claim_id));
                    }
                    calls => panic!("attempt {attempt}: unexpected store calls {calls:?}"),
                }
            }
        }
    }

    #[tokio::test]
    async fn event_load_error_retries_without_http_request() {
        let (routes, relay_keypair, delivery) = delivery_fixture(1);
        let store = MockStore::loading(Err("database unavailable".to_owned()));
        let transport = MockTransport::new(Ok(StatusCode::NO_CONTENT));

        deliver_one(
            &routes,
            &relay_keypair,
            &store,
            &transport,
            delivery.clone(),
        )
        .await;

        assert_eq!(transport.request_count(), 0);
        assert!(matches!(
            store.calls().as_slice(),
            [StoreCall::Retry(id, claim_id, _)] if *id == delivery.id && *claim_id == delivery.claim_id
        ));
    }

    #[test]
    fn exhausted_event_load_errors_count_as_failed() {
        let (routes, relay_keypair, delivery) =
            delivery_fixture(buzz_db::operator_listener::MAX_DELIVERY_ATTEMPTS);
        let store = MockStore::loading(Err("database unavailable".to_owned()));
        let transport = MockTransport::new(Ok(StatusCode::NO_CONTENT));

        let outcomes = delivery_outcomes(deliver_one(
            &routes,
            &relay_keypair,
            &store,
            &transport,
            delivery.clone(),
        ));

        assert_eq!(outcomes, [("failed".to_owned(), 1)]);
        assert_eq!(transport.request_count(), 0);
        assert_eq!(
            store.calls(),
            [StoreCall::Fail(delivery.id, delivery.claim_id)]
        );
    }

    #[tokio::test]
    async fn rate_limit_and_server_errors_retry_with_exponential_delay() {
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let (routes, relay_keypair, delivery) = delivery_fixture(3);
            let store = MockStore::default();
            let transport = MockTransport::new(Ok(status));
            let before = Utc::now() + TimeDelta::seconds(4);

            deliver_one(
                &routes,
                &relay_keypair,
                &store,
                &transport,
                delivery.clone(),
            )
            .await;

            let after = Utc::now() + TimeDelta::seconds(4);
            assert_eq!(transport.request_count(), 1, "HTTP {status}");
            assert!(transport.take_request().is_some());
            let calls = store.calls();
            assert_eq!(calls.len(), 1, "HTTP {status}");
            match &calls[0] {
                StoreCall::Retry(id, claim_id, next) => {
                    assert_eq!(*id, delivery.id);
                    assert_eq!(*claim_id, delivery.claim_id);
                    assert!((before..=after).contains(next));
                }
                call => panic!("expected HTTP {status} retry, got {call:?}"),
            }
        }
    }

    #[tokio::test]
    async fn deterministic_client_error_fails_without_retrying() {
        let (routes, relay_keypair, delivery) = delivery_fixture(1);
        let store = MockStore::default();
        let transport = MockTransport::new(Ok(StatusCode::BAD_REQUEST));

        deliver_one(
            &routes,
            &relay_keypair,
            &store,
            &transport,
            delivery.clone(),
        )
        .await;

        assert_eq!(transport.request_count(), 1);
        assert!(transport.take_request().is_some());
        assert_eq!(
            store.calls(),
            [StoreCall::Fail(delivery.id, delivery.claim_id)]
        );
    }

    async fn read_http_request(stream: &mut TcpStream) -> (String, Vec<u8>, String) {
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader
            .read_line(&mut request_line)
            .await
            .expect("read request line");

        let mut content_length = 0;
        let mut authorization = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read header");
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().expect("valid content length");
                } else if name.eq_ignore_ascii_case("authorization") {
                    authorization = value.trim().to_owned();
                }
            }
        }

        let mut body = vec![0; content_length];
        reader
            .read_exact(&mut body)
            .await
            .expect("read request body");
        (request_line, body, authorization)
    }

    #[tokio::test]
    async fn successful_http_delivery_is_signed_and_completes_claim() {
        for root in [None, Some(vec![0x33; 32])] {
            use nostr::nips::nip98::{verify_auth_header, HttpMethod};

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("HTTP listener");
            let endpoint = url::Url::parse(&format!(
                "http://{}/mentions",
                listener.local_addr().expect("listener address")
            ))
            .expect("HTTP endpoint");
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("accept delivery");
                let request = read_http_request(&mut stream).await;
                stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await
                    .expect("write success response");
                request
            });
            let (_, relay_keypair, mut delivery) = delivery_fixture(1);
            delivery.thread_root_event_id = root.clone();
            let routes =
                HashMap::from([(hex::encode(&delivery.listener_pubkey), endpoint.clone())]);
            let store = MockStore::default();
            let http = build_delivery_http_client(Duration::from_secs(2)).expect("delivery client");
            let transport = ReqwestDeliveryTransport { http: &http };

            deliver_one(
                &routes,
                &relay_keypair,
                &store,
                &transport,
                delivery.clone(),
            )
            .await;

            let (request_line, body, authorization) =
                tokio::time::timeout(Duration::from_secs(2), server)
                    .await
                    .expect("HTTP server completed")
                    .expect("HTTP server task");
            assert!(request_line.starts_with("POST /mentions HTTP/1.1"));
            let signer = verify_auth_header(
                &authorization,
                &endpoint,
                HttpMethod::POST,
                nostr::Timestamp::now(),
                Some(&body),
            )
            .expect("valid signature binding the HTTP endpoint and body");
            assert_eq!(signer, relay_keypair.public_key());
            let payload: serde_json::Value =
                serde_json::from_slice(&body).expect("notification JSON");
            assert_eq!(payload["pubkey"], hex::encode(&delivery.target_pubkey));
            assert_eq!(payload["event_id"], hex::encode(&delivery.event_id));
            match &root {
                Some(root) => assert_eq!(payload["thread_root_event_id"], hex::encode(root)),
                None => assert!(payload.get("thread_root_event_id").is_none()),
            }

            assert_eq!(
                store.calls(),
                [StoreCall::Complete(delivery.id, delivery.claim_id)]
            );
        }
    }

    #[tokio::test]
    async fn redirect_response_fails_delivery_without_retrying() {
        let source = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("source listener");
        let source_addr = source.local_addr().expect("source address");
        let target = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("target listener");
        let target_addr = target.local_addr().expect("target address");
        let target_url = format!("http://{target_addr}/redirected");
        let target_task = tokio::spawn(async move {
            match tokio::time::timeout(Duration::from_secs(1), target.accept()).await {
                Ok(Ok((mut stream, _))) => {
                    let request = read_http_request(&mut stream).await;
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .expect("write target success response");
                    Some(request)
                }
                Ok(Err(error)) => panic!("accept target request: {error}"),
                Err(_) => None,
            }
        });
        let (_, relay_keypair, delivery) = delivery_fixture(1);
        let source_url =
            url::Url::parse(&format!("http://{source_addr}/mentions")).expect("source URL");
        let routes = HashMap::from([(hex::encode(&delivery.listener_pubkey), source_url)]);
        let store = MockStore::default();
        let http = build_delivery_http_client(Duration::from_secs(2)).expect("delivery client");
        let transport = ReqwestDeliveryTransport { http: &http };

        let source_task = tokio::spawn(async move {
            let (mut stream, _) = source.accept().await.expect("accept source request");
            let request = read_http_request(&mut stream).await;
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write redirect response");
            let second_request = tokio::time::timeout(Duration::from_millis(250), source.accept())
                .await
                .is_ok();
            (request, second_request)
        });

        deliver_one(
            &routes,
            &relay_keypair,
            &store,
            &transport,
            delivery.clone(),
        )
        .await;

        let (request, second_source_request) =
            tokio::time::timeout(Duration::from_secs(2), source_task)
                .await
                .expect("source server completed")
                .expect("source server task");
        assert!(request.0.starts_with("POST /mentions HTTP/1.1"));
        assert!(!request.1.is_empty());
        assert!(
            !second_source_request,
            "source received more than one request"
        );
        let target_request = tokio::time::timeout(Duration::from_secs(2), target_task)
            .await
            .expect("target server completed")
            .expect("target server task");
        assert_eq!(
            store.calls(),
            [StoreCall::Fail(delivery.id, delivery.claim_id)]
        );
        assert!(
            target_request.is_none(),
            "redirect target unexpectedly received a request"
        );
    }

    #[test]
    fn exhausted_delivery_attempts_fail_permanently() {
        let (routes, relay_keypair, delivery) =
            delivery_fixture(buzz_db::operator_listener::MAX_DELIVERY_ATTEMPTS);
        let store = MockStore::default();
        let transport = MockTransport::new(Err("connection reset".to_owned()));

        let outcomes = delivery_outcomes(deliver_one(
            &routes,
            &relay_keypair,
            &store,
            &transport,
            delivery.clone(),
        ));

        assert_eq!(outcomes, [("failed".to_owned(), 1)]);
        assert!(transport.take_request().is_some());
        assert_eq!(
            store.calls(),
            [StoreCall::Fail(delivery.id, delivery.claim_id)]
        );
    }
}
