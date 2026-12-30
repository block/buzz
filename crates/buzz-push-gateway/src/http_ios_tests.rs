//! iOS enrollment through the public router, with App Attest verified against
//! the test root. Generated credential certificates expire a year after issue,
//! so a second gateway whose clock runs past that year sees them expired.
use super::*;
use crate::{
    app_attest::testing::{self, build_test_attestation_over},
    authority::MemoryAuthorityStore,
    grant::{GrantKey, GrantKeyring},
    token::{TokenKey, TokenKeyring},
};
use axum::{body::Body, http::Request};
use serde_json::{json, Value};
use tower::ServiceExt;

const APP_ID: &str = "TEAMID.com.example.buzz";
const APNS_TOKEN: &str = "0a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9";
const DAY: i64 = 86_400;
/// Past the generated certificates' one-year validity.
const AFTER_EXPIRY: i64 = 366 * DAY;

fn issue_time() -> i64 {
    testing::now()
}

fn after_expiry() -> i64 {
    testing::now() + AFTER_EXPIRY
}

struct NoTransport;

#[async_trait::async_trait]
impl PushTransport for NoTransport {
    async fn send(&self, _: DeliveryAttempt, _: &str) -> DeliveryOutcome {
        panic!("enrollment never delivers")
    }
}

fn gateway(authority: Arc<dyn AuthorityStore>, now: fn() -> i64) -> Router {
    let (app, _) = router(AppState {
        grant_keyring: Arc::new(
            GrantKeyring::new(vec![GrantKey::new("test", &[1; 32]).unwrap()]).unwrap(),
        ),
        authority,
        token_keyring: Arc::new(
            TokenKeyring::new(vec![TokenKey::new("test", &[2; 32]).unwrap()]).unwrap(),
        ),
        application: Arc::new(ApplicationRuntime {
            app_attest: Arc::new(AppAttestVerifier::with_test_root(APP_ID)),
            transport: Arc::new(NoTransport),
            android: None,
        }),
        max_grant_lifetime_seconds: 600,
        max_installation_lifetime_seconds: 400 * DAY,
        endpoint_quota_window_seconds: 60,
        endpoint_quota_max_deliveries: 10,
        signed_calls: Arc::new(crate::signed_call_limiter::SignedCallLimiter::new(
            60, 1_000,
        )),
        now,
        accepting: Arc::new(AtomicBool::new(true)),
    });
    app
}

async fn post(app: &Router, path: &str, body: &Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A fresh challenge and an attested enrollment request over it, as the
/// phone builds one.
async fn enrollment_request(app: &Router, expires_at: i64) -> Value {
    let (status, challenge) = post(app, "/v1/installations/challenges", &json!({"v": 1})).await;
    assert_eq!(status, StatusCode::OK);
    let challenge_id: uuid::Uuid = challenge["challenge_id"].as_str().unwrap().parse().unwrap();
    let text = challenge["challenge"].as_str().unwrap();
    let attestation = build_test_attestation_over(APP_ID, |key_id| {
        transcript(
            "buzz.push.enroll.v1",
            &EnrollTranscript {
                v: 1,
                audience: ENROLL_AUDIENCE,
                challenge_id,
                challenge: text,
                key_id,
                endpoint: APNS_TOKEN,
                endpoint_epoch: 1,
                expires_at,
            },
        )
        .unwrap()
        .into_bytes()
    });
    json!({
        "v": 1,
        "challenge_id": challenge_id,
        "challenge": text,
        "key_id": attestation.key_id,
        "attestation": STANDARD.encode(attestation.cbor),
        "endpoint": APNS_TOKEN,
        "endpoint_epoch": 1,
        "expires_at": expires_at,
    })
}

#[tokio::test]
async fn committed_enrollment_replays_after_its_certificate_expires() {
    let authority = Arc::new(MemoryAuthorityStore::default());
    let issued = gateway(authority.clone(), issue_time);
    let expires_at = issue_time() + AFTER_EXPIRY + 4 * DAY;
    let request = enrollment_request(&issued, expires_at).await;
    let (status, committed) = post(&issued, "/v1/installations", &request).await;
    assert_eq!(status, StatusCode::CREATED, "{committed}");
    assert!(
        committed["installation_handle"]
            .as_str()
            .is_some_and(|handle| !handle.is_empty()),
        "{committed}"
    );

    // The phone never saw the answer and replays the exact request later.
    let later = gateway(authority, after_expiry);
    let (status, replayed) = post(&later, "/v1/installations", &request).await;
    assert_eq!(status, StatusCode::CREATED, "{replayed}");
    assert_eq!(replayed, committed);
}

#[tokio::test]
async fn expired_attestation_commits_nothing_new() {
    let expires_at = after_expiry() + 4 * DAY;

    // A token that already has an installation, and a new key for it whose
    // certificate has expired by the time it arrives. The challenge comes from
    // the later gateway, so the certificate is the only thing expired: the
    // request is rejected as an attestation, not as a conflicting install.
    let taken = Arc::new(MemoryAuthorityStore::default());
    let issued = gateway(taken.clone(), issue_time);
    let request = enrollment_request(&issued, expires_at).await;
    let (status, _) = post(&issued, "/v1/installations", &request).await;
    assert_eq!(status, StatusCode::CREATED);
    let later = gateway(taken.clone(), after_expiry);
    let fresh = enrollment_request(&later, expires_at).await;
    let (status, body) = post(&later, "/v1/installations", &fresh).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "invalid_attestation");
    assert_eq!(taken.installation_count(), 1);

    // Nor does one that would be the token's first installation.
    let free = Arc::new(MemoryAuthorityStore::default());
    let later = gateway(free.clone(), after_expiry);
    let fresh = enrollment_request(&later, expires_at).await;
    let (status, body) = post(&later, "/v1/installations", &fresh).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["error"], "invalid_attestation");
    assert_eq!(free.installation_count(), 0);
}
