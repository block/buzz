//! Public intake: `POST /v1/webhooks/{integration_id}`.
//!
//! ```text
//! provider ──POST──▶ host == delivery host? ──▶ enabled? ──▶ adapter.verify
//!                                                                        (opened secrets)
//!                                                                              │
//!                     202 queued / 200 duplicate ◀── admit_delivery (quota + insert)
//! ```
//!
//! The intake path never calls the relay. A delivery is acknowledged once its
//! row is committed; verification happens before any write. The rate limit
//! sits after verification so an unauthenticated caller cannot spend an
//! integration's budget; it bounds how fast verified events reach the queue.
use crate::http::{error, AppState};
use crate::metrics::{record_intake, IntakeOutcome};
use crate::providers::{adapter, VerificationSecret, VerifyError};
use crate::store::{InsertOutcome, NewDelivery, Provider};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{header::HOST, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Json, Response},
    routing::post,
    Extension, Router,
};
use chrono::{Duration, SubsecRound};
use std::sync::Arc;
use tokio::sync::Semaphore;
use uuid::Uuid;

/// Intake routes, mounted on the public router only.
pub fn routes() -> Router<AppState> {
    Router::new().route("/v1/webhooks/{integration_id}", post(receive))
}

fn request_host(headers: &HeaderMap) -> Option<String> {
    let host = headers.get(HOST)?.to_str().ok()?.trim();
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

fn reply(outcome: IntakeOutcome, status: StatusCode, code: &'static str) -> Response {
    record_intake(outcome);
    error(status, code)
}

async fn receive(
    State(state): State<AppState>,
    Path(integration_id): Path<Uuid>,
    uri: Uri,
    headers: HeaderMap,
    Extension(permits): Extension<Arc<Semaphore>>,
    body: Bytes,
) -> Response {
    // Held for the store work below, not the body read that preceded it.
    let Ok(_permit) = permits.try_acquire() else {
        return reply(
            IntakeOutcome::Unavailable,
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
        );
    };
    let now = (state.now)().trunc_subsecs(6);
    let integration = match state.store.integration(integration_id).await {
        Ok(Some(integration)) => integration,
        Ok(None) => return reply(IntakeOutcome::NotFound, StatusCode::NOT_FOUND, "not_found"),
        Err(_) => {
            return reply(
                IntakeOutcome::Unavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
            )
        }
    };
    if request_host(&headers).as_deref()
        != Some(state.delivery_host(integration.provider, &integration.community_host))
    {
        return reply(IntakeOutcome::NotFound, StatusCode::NOT_FOUND, "not_found");
    }
    // Path<Uuid> decodes escapes and accepts aliases that a literal edge rule may miss.
    if integration.provider == Provider::Internal
        && uri.path() != format!("/v1/webhooks/{integration_id}")
    {
        return reply(IntakeOutcome::NotFound, StatusCode::NOT_FOUND, "not_found");
    }
    if integration.disabled_at.is_some() {
        return reply(
            IntakeOutcome::Disabled,
            StatusCode::GONE,
            "integration_disabled",
        );
    }
    let adapter = adapter(integration.provider);
    let sealed = match state.store.verifying_secrets(integration_id, now).await {
        Ok(sealed) => sealed,
        Err(_) => {
            return reply(
                IntakeOutcome::Unavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
            )
        }
    };
    if sealed.is_empty() {
        return reply(
            IntakeOutcome::PendingSecret,
            StatusCode::CONFLICT,
            "pending_secret",
        );
    }
    let secrets: Vec<_> = sealed
        .iter()
        .filter_map(|secret| {
            let plaintext = state.secrets.open(&secret.ciphertext).ok()?;
            Some(VerificationSecret {
                id: secret.id,
                plaintext,
            })
        })
        .collect();
    if secrets.is_empty() {
        tracing::error!(%integration_id, "no stored secret opens with the configured keyring");
        return reply(
            IntakeOutcome::Unavailable,
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
        );
    }
    let verified = match adapter.verify(
        &headers,
        &body,
        &secrets,
        now,
        Duration::seconds(state.intake.timestamp_tolerance_seconds),
    ) {
        Ok(verified) => verified,
        Err(
            VerifyError::MissingSignature | VerifyError::BadSignature | VerifyError::StaleTimestamp,
        ) => {
            return reply(
                IntakeOutcome::Unauthorized,
                StatusCode::UNAUTHORIZED,
                "unauthorized",
            )
        }
        Err(VerifyError::MalformedHeaders | VerifyError::UnsupportedEvent) => {
            return reply(
                IntakeOutcome::Invalid,
                StatusCode::BAD_REQUEST,
                "invalid_delivery",
            )
        }
    };
    let delivery_id = verified.delivery_id.clone();
    let outcome = state
        .store
        .admit_delivery(
            NewDelivery {
                integration_id,
                secret_id: verified.secret_id,
                delivery_id: delivery_id.clone(),
                event_type: verified.event_type,
                body: body.to_vec(),
                received_at: now,
            },
            state.rate_limit_per_minute,
        )
        .await;
    match outcome {
        Ok(InsertOutcome::Inserted) => {
            record_intake(IntakeOutcome::Queued);
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({ "delivery_id": delivery_id, "state": "queued" })),
            )
                .into_response()
        }
        Ok(InsertOutcome::Duplicate) => {
            record_intake(IntakeOutcome::Duplicate);
            (
                StatusCode::OK,
                Json(serde_json::json!({ "delivery_id": delivery_id, "state": "duplicate" })),
            )
                .into_response()
        }
        Ok(InsertOutcome::RateLimited) => reply(
            IntakeOutcome::RateLimited,
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
        ),
        Ok(InsertOutcome::MissingIntegration) => {
            reply(IntakeOutcome::NotFound, StatusCode::NOT_FOUND, "not_found")
        }
        Ok(InsertOutcome::InvalidSecret) => reply(
            IntakeOutcome::Unauthorized,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
        ),
        Err(_) => reply(
            IntakeOutcome::Unavailable,
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::IntakeLimits;
    use crate::secrets::{SecretKey, SecretKeyring};
    use crate::store::{DeliveryState, IntegrationConfig, MemoryStore, Mutation, Operation, Store};
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use chrono::Utc;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    use std::sync::Arc;
    use tower::ServiceExt;

    const HOST_NAME: &str = "acme.communities.example.org";

    struct Fixture {
        public: Router,
        store: Arc<MemoryStore>,
        id: Uuid,
    }

    async fn fixture(provider: Provider, per_minute: u32) -> Fixture {
        fixture_with_hosts(provider, per_minute, None, Default::default()).await
    }

    async fn fixture_with_hosts(
        provider: Provider,
        per_minute: u32,
        public_host: Option<Arc<str>>,
        provider_hosts: std::collections::HashMap<String, String>,
    ) -> Fixture {
        let store = Arc::new(MemoryStore::default());
        let secrets =
            Arc::new(SecretKeyring::new(vec![SecretKey::new("test", &[9; 32]).unwrap()]).unwrap());
        let id = Uuid::new_v4();
        let now = Utc::now();
        store
            .apply(
                Operation {
                    operation_id: Uuid::new_v4(),
                    integration_id: id,
                    revision: 1,
                    mutation: Mutation::CreateIntegration {
                        registration: None,
                        community_host: HOST_NAME.into(),
                        provider,
                        config: IntegrationConfig::default(),
                    },
                },
                now,
            )
            .await
            .unwrap();
        let state = AppState {
            store: store.clone(),
            secrets,
            user_management: None,
            intake: IntakeLimits {
                max_body_bytes: 1024,
                concurrency: 32,
                timeout: std::time::Duration::from_secs(10),
                timestamp_tolerance_seconds: 300,
            },
            rate_limit_per_minute: per_minute,
            now: Utc::now,
            draining: tokio_util::sync::CancellationToken::new(),
            public_scheme: crate::config::RelayScheme::Https,
            public_host,
            provider_hosts: Arc::new(provider_hosts),
        };
        let public = crate::http::router(state);
        Fixture { public, store, id }
    }

    async fn set_secret(fx: &Fixture, revision: i64, secret: &[u8], grace_secs: i64) {
        let keyring = SecretKeyring::new(vec![SecretKey::new("test", &[9; 32]).unwrap()]).unwrap();
        fx.store
            .apply(
                Operation {
                    operation_id: Uuid::new_v4(),
                    integration_id: fx.id,
                    revision,
                    mutation: Mutation::PutSecret {
                        binding: None,
                        ciphertext: keyring.seal(secret).unwrap(),
                        grace: Duration::seconds(grace_secs),
                    },
                },
                Utc::now(),
            )
            .await
            .unwrap();
    }

    fn hmac_hex(secret: &[u8], body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    async fn deliver(
        fx: &Fixture,
        host: &str,
        secret: &[u8],
        delivery_id: &str,
        body: &[u8],
    ) -> (StatusCode, serde_json::Value) {
        let request = Request::post(format!("/v1/webhooks/{}", fx.id))
            .header("host", host)
            .header("content-type", "application/json")
            .header("x-github-delivery", delivery_id)
            .header("x-github-event", "pull_request")
            .header(
                "x-hub-signature-256",
                format!("sha256={}", hmac_hex(secret, body)),
            )
            .body(Body::from(body.to_vec()))
            .unwrap();
        let response = fx.public.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    #[tokio::test]
    async fn provider_host_is_required_only_for_its_provider() {
        for (provider, accepted, rejected) in [
            (
                Provider::Internal,
                "internal-hooks.example.org",
                "hooks.example.org",
            ),
            (
                Provider::Github,
                "hooks.example.org",
                "internal-hooks.example.org",
            ),
        ] {
            let fx = fixture_with_hosts(
                provider,
                100,
                Some(Arc::from("hooks.example.org")),
                [("internal".into(), "internal-hooks.example.org".into())].into(),
            )
            .await;
            // No secret is installed: CONFLICT proves the request passed the host check.
            assert_eq!(
                deliver(&fx, accepted, b"secret", "d1", b"{}").await.0,
                StatusCode::CONFLICT
            );
            assert_eq!(
                deliver(&fx, rejected, b"secret", "d1", b"{}").await.0,
                StatusCode::NOT_FOUND
            );
        }
    }

    #[tokio::test]
    async fn verified_deliveries_are_queued_once_and_stored_byte_for_byte() {
        let fx = fixture(Provider::Github, 100).await;
        let body = br#"{"action":"opened","pull_request":{"number":7}}"#;

        let (status, json) = deliver(&fx, HOST_NAME, b"whsec", "d1", body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["error"], "pending_secret");

        set_secret(&fx, 2, b"whsec", 0).await;
        let (status, json) = deliver(&fx, HOST_NAME, b"whsec", "d1", body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{json}");
        assert_eq!(
            json,
            serde_json::json!({ "delivery_id": "d1", "state": "queued" })
        );

        let (status, json) = deliver(&fx, HOST_NAME, b"whsec", "d1", body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["state"], "duplicate");

        let stored = fx.store.delivery(fx.id, "d1").unwrap();
        assert_eq!(stored.state, DeliveryState::Queued);
        assert_eq!(stored.delivery.body, body.to_vec());
        assert_eq!(stored.delivery.event_type, "pull_request.opened");
        assert_eq!(stored.next_attempt_at, Some(stored.delivery.received_at));
    }

    #[tokio::test]
    async fn internal_delivery_requires_the_literal_canonical_id() {
        let fx = fixture(Provider::Internal, 100).await;
        // A pending secret means the request reached the signature gate.
        for (id, expected) in [
            (fx.id.to_string(), StatusCode::CONFLICT),
            (fx.id.simple().to_string(), StatusCode::NOT_FOUND),
            (fx.id.urn().to_string(), StatusCode::NOT_FOUND),
            (fx.id.braced().to_string(), StatusCode::NOT_FOUND),
            (
                fx.id.to_string().replacen('-', "%2D", 1),
                StatusCode::NOT_FOUND,
            ),
        ] {
            let req = Request::post(format!("/v1/webhooks/{id}"))
                .header("host", HOST_NAME)
                .body(Body::empty())
                .unwrap();
            let response = fx.public.clone().oneshot(req).await.unwrap();
            assert_eq!(response.status(), expected, "{id}");
        }
    }

    #[tokio::test]
    async fn internal_deliveries_require_the_internal_signature_and_deduplicate_by_event_id() {
        let fx = fixture(Provider::Internal, 100).await;
        let body = br#"{"event_id":"build-42"}"#;
        let post = |header: &'static str, secret: &[u8], body: &[u8]| {
            let req = Request::post(format!("/v1/webhooks/{}", fx.id))
                .header("host", HOST_NAME)
                .header(header, format!("v1={}", hmac_hex(secret, body)))
                .body(Body::from(body.to_vec()))
                .unwrap();
            fx.public.clone().oneshot(req)
        };
        set_secret(&fx, 2, b"whsec", 0).await;
        for (header, secret, expected) in [
            (
                "x-pagerduty-signature",
                &b"whsec"[..],
                StatusCode::UNAUTHORIZED,
            ),
            ("x-internal-signature", b"wrong", StatusCode::UNAUTHORIZED),
            ("x-internal-signature", b"whsec", StatusCode::ACCEPTED),
            ("x-internal-signature", b"whsec", StatusCode::OK),
        ] {
            assert_eq!(post(header, secret, body).await.unwrap().status(), expected);
        }
        let nested_id_only = br#"{"event":{"id":"build-43","event_type":"build.completed"}}"#;
        let response = post("x-internal-signature", b"whsec", nested_id_only)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        for (event_id, expected) in [
            (serde_json::json!(""), StatusCode::BAD_REQUEST),
            (serde_json::json!(42), StatusCode::BAD_REQUEST),
            (serde_json::json!("a".repeat(256)), StatusCode::ACCEPTED),
            (serde_json::json!("a".repeat(257)), StatusCode::BAD_REQUEST),
        ] {
            let payload = serde_json::json!({ "event_id": event_id }).to_string();
            let response = post("x-internal-signature", b"whsec", payload.as_bytes())
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{payload}");
        }
        let stored = fx.store.delivery(fx.id, "build-42").unwrap();
        assert_eq!(stored.delivery.event_type, "webhook");

        let custom = br#"{"event_id":"build-43","event":{"event_type":123},"result":"passed"}"#;
        let response = post("x-internal-signature", b"whsec", custom)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let stored = fx.store.delivery(fx.id, "build-43").unwrap();
        assert_eq!(stored.delivery.event_type, "webhook");
        assert_eq!(stored.delivery.body, custom);
    }

    #[tokio::test]
    async fn launchdarkly_signed_audit_id_deduplicates_at_intake() {
        let fx = fixture(Provider::Launchdarkly, 100).await;
        set_secret(&fx, 2, b"secret", 0).await;
        let post = |body: &[u8], secret: &[u8]| {
            let req = Request::post(format!("/v1/webhooks/{}", fx.id))
                .header("host", HOST_NAME)
                .header("x-ld-signature", hmac_hex(secret, body))
                .body(Body::from(body.to_vec()))
                .unwrap();
            fx.public.clone().oneshot(req)
        };
        let body = br#"{"_id":"audit-42","kind":"flag","name":"Example"}"#;
        assert_eq!(
            post(body, b"wrong").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(br#"{}"#, b"secret").await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post(body, b"secret").await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        let retry = br#"{"_id":"audit-42","kind":"flag","name":"Example updated"}"#;
        assert_eq!(
            post(retry, b"secret").await.unwrap().status(),
            StatusCode::OK
        );
        let stored = fx.store.delivery(fx.id, "audit-42").unwrap();
        assert_eq!(stored.delivery.event_type, "flag");
        assert_eq!(stored.delivery.body, body);
        let nonflag = br#"{"_id":"audit-43","kind":"member"}"#;
        assert_eq!(
            post(nonflag, b"secret").await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        assert!(fx.store.delivery(fx.id, "audit-43").is_none());
    }

    #[tokio::test]
    async fn buildkite_signature_freshness_and_replay_are_enforced_by_router() {
        let fx = fixture(Provider::Buildkite, 100).await;
        let body = br#"{"event":"build.finished","build":{"id":"build-42","state":"failed"},"pipeline":{"id":"pipeline-1","slug":"example"}}"#;
        let post = |body: &[u8], timestamp: i64, signing_timestamp: i64, secret: &[u8]| {
            let signed = [signing_timestamp.to_string().as_bytes(), b".", body].concat();
            let signature = hmac_hex(secret, &signed);
            let req = Request::post(format!("/v1/webhooks/{}", fx.id))
                .header("host", HOST_NAME)
                .header(
                    "x-buildkite-signature",
                    format!("timestamp={timestamp},signature={signature}"),
                )
                .body(Body::from(body.to_vec()))
                .unwrap();
            fx.public.clone().oneshot(req)
        };
        let now = Utc::now().timestamp();
        assert_eq!(
            post(body, now, now, b"secret").await.unwrap().status(),
            StatusCode::CONFLICT
        );
        set_secret(&fx, 2, b"secret", 0).await;
        assert_eq!(
            post(body, now, now, b"wrong").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(body, now, now - 1, b"secret").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(body, now - 600, now - 600, b"secret")
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            post(body, now + 600, now + 600, b"secret")
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let other_event = br#"{"event":"build.running","build":{"id":"build-42"},"pipeline":{"id":"pipeline-1"}}"#;
        assert_eq!(
            post(other_event, now, now, b"secret")
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post(body, now, now, b"secret").await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        assert_eq!(
            post(body, now + 1, now + 1, b"secret")
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let delivery_id = {
            use sha2::Digest;
            hex::encode(Sha256::digest(body))
        };
        let stored = fx.store.delivery(fx.id, &delivery_id).unwrap();
        assert_eq!(stored.delivery.event_type, "build.finished");
        assert_eq!(stored.delivery.body, body);
    }

    #[tokio::test]
    async fn rootly_signature_freshness_and_event_id_replay_are_enforced_by_router() {
        let fx = fixture(Provider::Rootly, 100).await;
        set_secret(&fx, 2, b"old", 0).await;
        set_secret(&fx, 3, b"new", 600).await;
        let body = br#"{"event":{"id":"evt-1","type":"incident.created","issued_at":"2026-12-18T00:00:00Z"},"data":{"id":"inc-1"}}"#;
        let post = |body: &[u8], timestamp: i64, secret: &[u8]| {
            let signed = [timestamp.to_string().as_bytes(), body].concat();
            let signature = hmac_hex(secret, &signed);
            let req = Request::post(format!("/v1/webhooks/{}", fx.id))
                .header("host", HOST_NAME)
                .header(
                    "x-rootly-signature",
                    format!("t={timestamp},v1={signature}"),
                )
                .body(Body::from(body.to_vec()))
                .unwrap();
            fx.public.clone().oneshot(req)
        };
        let now = Utc::now().timestamp();
        for (timestamp, secret) in [
            (now, &b"wrong"[..]),
            (now - 3_600, b"new"),
            (now + 3_600, b"new"),
        ] {
            assert_eq!(
                post(body, timestamp, secret).await.unwrap().status(),
                StatusCode::UNAUTHORIZED,
                "{timestamp} {secret:?}"
            );
        }
        let untyped = br#"{"event":{"id":"evt-2"}}"#;
        assert_eq!(
            post(untyped, now, b"new").await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        // A retry whose timestamp is older than the 5 minute gateway default still lands.
        assert_eq!(
            post(body, now - 400, b"new").await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        // The same event id is a duplicate whatever the timestamp or signing secret.
        for (timestamp, secret) in [(now, &b"new"[..]), (now + 1, b"old")] {
            let response = post(body, timestamp, secret).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        let stored = fx.store.delivery(fx.id, "evt-1").unwrap();
        assert_eq!(stored.delivery.event_type, "incident.created");
        assert_eq!(stored.delivery.body, body);
        assert!(fx.store.delivery(fx.id, "evt-2").is_none());
    }

    #[tokio::test]
    async fn host_binding_disablement_and_signatures_gate_intake() {
        let fx = fixture(Provider::Github, 100).await;
        set_secret(&fx, 2, b"whsec", 0).await;
        let body = br#"{"action":"opened"}"#;

        let (status, _) = deliver(&fx, "other.communities.example.org", b"whsec", "d1", body).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = deliver(&fx, &format!("{HOST_NAME}:443"), b"whsec", "d1", body).await;
        assert_eq!(status, StatusCode::ACCEPTED);

        let (status, _) = deliver(&fx, HOST_NAME, b"wrong", "d2", body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(fx.store.delivery(fx.id, "d2").is_none());

        let (status, _) = deliver(&fx, HOST_NAME, b"whsec", "", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let unknown = Request::post(format!("/v1/webhooks/{}", Uuid::new_v4()))
            .header("host", HOST_NAME)
            .body(Body::from("{}"))
            .unwrap();
        let response = fx.public.clone().oneshot(unknown).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        fx.store
            .apply(
                Operation {
                    operation_id: Uuid::new_v4(),
                    integration_id: fx.id,
                    revision: 3,
                    mutation: Mutation::Disable,
                },
                Utc::now(),
            )
            .await
            .unwrap();
        let (status, json) = deliver(&fx, HOST_NAME, b"whsec", "d3", body).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(json["error"], "integration_disabled");
    }

    #[tokio::test]
    async fn rotated_secrets_verify_through_their_grace_window() {
        let fx = fixture(Provider::Github, 100).await;
        set_secret(&fx, 2, b"old", 0).await;
        set_secret(&fx, 3, b"new", 600).await;
        let body = br#"{"action":"closed"}"#;
        let (status, _) = deliver(&fx, HOST_NAME, b"old", "d1", body).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, _) = deliver(&fx, HOST_NAME, b"new", "d2", body).await;
        assert_eq!(status, StatusCode::ACCEPTED);

        set_secret(&fx, 4, b"newest", 0).await;
        let (status, _) = deliver(&fx, HOST_NAME, b"new", "d3", body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = deliver(&fx, HOST_NAME, b"newest", "d3", body).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn floods_and_oversized_bodies_are_refused_before_storage() {
        let fx = fixture(Provider::Github, 2).await;
        set_secret(&fx, 2, b"whsec", 0).await;
        let body = br#"{"action":"opened"}"#;
        for _ in 0..3 {
            let (status, _) = deliver(&fx, HOST_NAME, b"wrong", "d0", body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, _) = deliver(&fx, HOST_NAME, b"whsec", "d1", body).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, _) = deliver(&fx, HOST_NAME, b"whsec", "d1", body).await;
        assert_eq!(status, StatusCode::OK);
        let (status, json) = deliver(&fx, HOST_NAME, b"whsec", "d3", body).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(json["error"], "rate_limited");
        assert!(fx.store.delivery(fx.id, "d3").is_none());

        let fx = fixture(Provider::Github, 100).await;
        set_secret(&fx, 2, b"whsec", 0).await;
        let big = vec![b' '; 1025];
        let (status, _) = deliver(&fx, HOST_NAME, b"whsec", "d4", &big).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn secrets_sealed_under_an_unknown_key_fail_closed() {
        let fx = fixture(Provider::Github, 100).await;
        let other = SecretKeyring::new(vec![SecretKey::new("other", &[1; 32]).unwrap()]).unwrap();
        fx.store
            .apply(
                Operation {
                    operation_id: Uuid::new_v4(),
                    integration_id: fx.id,
                    revision: 2,
                    mutation: Mutation::PutSecret {
                        binding: None,
                        ciphertext: other.seal(b"whsec").unwrap(),
                        grace: Duration::zero(),
                    },
                },
                Utc::now(),
            )
            .await
            .unwrap();
        let body = br#"{"action":"opened"}"#;
        let (status, json) = deliver(&fx, HOST_NAME, b"whsec", "d1", body).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json["error"], "temporarily_unavailable");
        assert!(fx.store.delivery(fx.id, "d1").is_none());
    }

    #[test]
    fn request_host_strips_ports_and_normalizes_case() {
        let mut h = HeaderMap::new();
        h.insert("host", "Acme.Example.ORG:8443".parse().unwrap());
        assert_eq!(request_host(&h).as_deref(), Some("acme.example.org"));
        h.insert("host", "[::1]:8080".parse().unwrap());
        assert_eq!(request_host(&h).as_deref(), Some("[::1]"));
        h.insert("host", ":8080".parse().unwrap());
        assert_eq!(request_host(&h), None);
        h.remove("host");
        assert_eq!(request_host(&h), None);
    }
}
