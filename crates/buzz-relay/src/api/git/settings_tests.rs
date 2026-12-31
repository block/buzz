//! Live route/store/clone regressions. Require explicit isolated service URLs;
//! never fall back to a developer's Desktop database.

// ── NIP-FI admission seam — settings route ──────────────────────────────────
//
// Proves that `authenticate()` in `git/settings.rs` routes through
// `admit_nip_fi_http_on_state`, not the raw bridge verifier.
//
// Falsifying mutation: replace the `admit_nip_fi_http_on_state(...)` call in
// `authenticate()` with the old raw `verify_bridge_auth_with_options(...)`.
// With that mutation, a valid NIP-98 proof for key B + assertion for key A
// (mismatched keys) would be admitted — the handler never checks key pairing.
// Without the mutation the request is denied 401 `authentication required\n`
// (MissingEvidence: no `Nostr-Federated-Identity` assertion header).
//
// The test here is: valid NIP-98 + Enforce mode + no assertion → 401 from
// `admit_nip_fi_http_on_state` (the same body the guard would produce if the
// guard itself fired).  The important invariant is that the HANDLER calls
// admission — the guard also fires, and both 401, so this is observationally
// equivalent to having only the guard.  However, the handler call is required
// by NIP-FI.md:516-533 for key pairing, which cannot be verified at the guard.
// The `#[ignore]` comment explains why a full key-pairing test needs JWT infra.
#[cfg(test)]
mod postgres_tests {
    use super::super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use base64::Engine;
    use buzz_db::Scope;
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use tower::ServiceExt;

    struct AlwaysFreshReplayGuard;

    impl buzz_auth::Nip98ReplayGuard for AlwaysFreshReplayGuard {
        fn try_mark_in_scope<'a>(
            &'a self,
            _scope: &'a str,
            _event_id: &'a nostr::EventId,
            _ttl_secs: u64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<bool, buzz_auth::AuthError>> + Send + 'a>,
        > {
            Box::pin(async { Ok(true) })
        }
    }

    /// Build a minimal Enforce-mode AppState that reaches the settings route.
    ///
    /// No issuers configured → `nip_fi_verifier = None` (DenyProtected startup path).
    /// The test fires before the verifier is needed: missing assertion → 401
    /// `MissingEvidence` before the verifier is consulted.
    async fn enforce_state() -> Option<Arc<AppState>> {
        let mut config = crate::config::Config::for_test();
        config.database_url = crate::test_support::database_url();
        config.redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        config.relay_url = "ws://nip-fi-settings-test.local".to_string();
        config.require_auth_token = true;
        config.require_relay_membership = false;
        config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
        config.nip_fi.communities =
            crate::nip_fi_core::test_support::any_host("https://relay.test");

        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .ok()?;
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .ok()?,
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;

        let (mut state, _audit_shutdown) = AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);
        Some(Arc::new(state))
    }

    fn nip98_get_token(keys: &Keys, url: &str) -> String {
        let tags = vec![
            Tag::parse(["u", url]).expect("u tag"),
            Tag::parse(["method", "GET"]).expect("method tag"),
            Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).expect("nonce tag"),
        ];
        let event = EventBuilder::new(Kind::Custom(27235), "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign NIP-98 event");
        format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event).unwrap())
        )
    }

    // ── R1 NIP-FI admission seam: settings GET, Enforce, no assertion → 401 ──
    //
    // Falsifying mutation: remove the `admit_nip_fi_http_on_state(...)` call
    // from `authenticate()` in `git/settings.rs`, replacing it with the old
    // raw bridge verifier.  With the old verifier, a valid NIP-98 token for any
    // community member would be admitted without key pairing — the response
    // would be 200 or a different status.  With the NIP-FI call present and no
    // assertion header, `admit_nip_fi_http_on_state` maps the absent header to
    // MissingEvidence (401, "authentication required\n", `WWW-Authenticate: Nostr`).
    //
    // Note: the outer router guard also fires on missing assertion, so a
    // missing-assertion test is not sufficient to distinguish "handler calls
    // admission" from "guard fires first".  A full key-pairing test requires a
    // real JWT infrastructure with a live JWKS endpoint — that lives in the
    // integration test suite.  This seam test focuses on the code path change
    // (verify_bridge_auth_with_options → admit_nip_fi_http_on_state) and confirms
    // the settings route is reachable in Enforce mode with valid NIP-98 auth.
    #[test]
    #[ignore = "requires Postgres"]
    fn nip_fi_enforce_settings_get_no_assertion_is_401() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(enforce_state()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!("nip-fi-settings-{}.local", uuid::Uuid::new_v4().simple());
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let keys = Keys::generate();
        // Use a dummy path (repo won't exist, but NIP-FI admission fires before the repo lookup).
        let path = format!(
            "/git/{}/test-repo/default-branch",
            keys.public_key().to_hex()
        );
        let url = format!("http://{host}{path}");
        let token = nip98_get_token(&keys, &url);

        let (status, body) = rt.block_on(async {
            use axum::body::to_bytes;
            let response = super::super::super::transport::git_router(state)
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(&path)
                        .header("host", &host)
                        .header("authorization", &token)
                        // No Nostr-Federated-Identity header — this is the no-assertion case.
                        .body(Body::empty())
                        .expect("build request"),
                )
                .await
                .expect("router oneshot");
            let status = response.status();
            let body = to_bytes(response.into_body(), 4096)
                .await
                .unwrap_or_default();
            (status, body)
        });

        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "NIP-FI Enforce: settings GET with valid NIP-98 + no assertion must deny 401 \
             [FI-TRACE-AUTHORITY-UNIFORM]. Falsifying mutation: replace \
             admit_nip_fi_http_on_state() in authenticate() with the raw bridge verifier — \
             a mismatched-key request would then be admitted."
        );
        // MissingEvidence body: "authentication required\n"
        assert_eq!(
            body.as_ref(),
            b"authentication required\n",
            "missing assertion must produce MissingEvidence body, not a NIP-98 auth challenge \
             or other error"
        );
    }

    // ── NIP-FI settings via build_router: key-pairing, OFF, POST protection ──
    //
    // These tests exercise the settings route through `build_router` (the full
    // relay router), which includes the `nip_fi_assertion_guard` middleware.
    // The key-pairing tests require a real `FederatedAssertionVerifier` seeded
    // with a static test key, so assertions signed by a known PKCS#8 key can
    // carry a chosen `nostr_pubkey` claim.
    //
    // ## Test key constants
    //
    // Same P-256 key as buzz-auth/src/nip_fi/verifier/tests.rs so
    // the construction pattern can be reviewed against a known-good example.
    const TEST_EC_PKCS8_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgcnxDM4EiirH9dHUE\nWZc759TX4s5PAn8kO5ovXSnGxCWhRANCAARFb6ZnsfkqOOXyEhj3KBQphGKF4vTa\nzhebbavbZ1ZoklqkF1cGg+jTO7rONAVEzXvXUWtV6CdDV+rybiVmFP2w\n-----END PRIVATE KEY-----\n"; // sadscan:disable np.pem.1 kingfisher.privkey.2 -- unchanged public ES256 test fixture
    const TEST_JWK_X: &str = "RW-mZ7H5Kjjl8hIY9ygUKYRiheL02s4Xm22r22dWaJI";
    const TEST_JWK_Y: &str = "WqQXVwaD6NM7us40BUTNe9dRa1XoJ0NX6vJuJWYU_bA";
    const TEST_KID: &str = "test-key-1";
    const TEST_ISSUER: &str = "https://issuer.test";
    const TEST_AUDIENCE: &str = "https://relay.test";

    /// Build an Enforce-mode state with a real `FederatedAssertionVerifier`
    /// seeded with the static test key.  Used for key-pairing tests.
    async fn enforce_state_with_verifier() -> Option<Arc<AppState>> {
        use buzz_auth::{
            FederatedAssertionVerifier, FreshnessClass, IssuerPolicy, IssuerRegistry,
            StaticIssuerKeySource, TokenClass, VerifyAssertion,
        };
        use jsonwebtoken::{jwk::JwkSet, Algorithm};

        let mut config = crate::config::Config::for_test();
        config.database_url = crate::test_support::database_url();
        config.redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        config.relay_url = "ws://nip-fi-settings-pairing-test.local".to_string();
        config.require_auth_token = true;
        config.require_relay_membership = false;
        config.nip_fi.mode = buzz_auth::NipFiMode::Enforce;
        config.nip_fi.communities =
            crate::nip_fi_core::test_support::any_host("https://relay.test");

        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .ok()?;
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .ok()?,
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;

        let (mut state, _audit_shutdown) = AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);

        // Build the verifier with a static key.
        let jwks: JwkSet = serde_json::from_value(serde_json::json!({
            "keys": [{
                "kty": "EC",
                "crv": "P-256",
                "use": "sig",
                "alg": "ES256",
                "kid": TEST_KID,
                "x": TEST_JWK_X,
                "y": TEST_JWK_Y
            }]
        }))
        .expect("valid test JWKS");

        let hard_deadline = chrono::Utc::now() + chrono::Duration::seconds(3600);
        let key_set = buzz_auth::AssertionKeySet::new_for_test(
            TEST_ISSUER.to_owned(),
            1,
            jwks,
            hard_deadline,
        )
        .expect("valid test key set");

        let jwks_contract = buzz_auth::JwksSourceContract::new(
            format!("{TEST_ISSUER}/.well-known/jwks.json"),
            300,
            3600,
        )
        .expect("valid jwks contract");

        let policy = IssuerPolicy::new(
            TEST_ISSUER.to_owned(),
            vec![TEST_AUDIENCE.to_owned()],
            TokenClass::DedicatedNipFi,
            FreshnessClass::OfflineJwt,
            vec![Algorithm::ES256],
            60,
            3600,
            None,
            jwks_contract,
        )
        .expect("valid issuer policy");

        let mut registry = IssuerRegistry::new();
        registry.insert(policy);

        let verifier: Arc<dyn VerifyAssertion> = Arc::new(FederatedAssertionVerifier::new(
            registry,
            StaticIssuerKeySource::new([key_set]),
        ));
        state.nip_fi_verifier = Some(verifier);

        Some(Arc::new(state))
    }

    /// Build an Off-mode state (no verifier needed).
    async fn off_state() -> Option<Arc<AppState>> {
        let mut config = crate::config::Config::for_test();
        config.database_url = crate::test_support::database_url();
        config.redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        config.relay_url = "ws://nip-fi-settings-off-test.local".to_string();
        config.require_auth_token = false;
        config.require_relay_membership = false;
        config.nip_fi.mode = buzz_auth::NipFiMode::Off;

        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .ok()?;
        let db = buzz_db::Db::from_pool(pool.clone());
        let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).ok()?;
        let pubsub = Arc::new(
            buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                .await
                .ok()?,
        );
        let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
        let auth = buzz_auth::AuthService::new();
        let search = buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
        let workflow_engine = Arc::new(buzz_workflow::WorkflowEngine::new(
            db.clone(),
            buzz_workflow::WorkflowConfig::default(),
        ));
        let media_storage = buzz_media::MediaStorage::new(&config.media).ok()?;

        let (mut state, _audit_shutdown) = AppState::new(
            config,
            db,
            redis_pool,
            audit,
            pubsub,
            auth,
            search,
            workflow_engine,
            Keys::generate(),
            media_storage,
        );
        state.nip98_replay = Arc::new(AlwaysFreshReplayGuard);

        Some(Arc::new(state))
    }

    /// Mint a signed ES256 NIP-FI assertion with the given `nostr_pubkey` claim.
    ///
    /// Uses the same static PKCS#8 PEM and key constants as the verifier above.
    fn mint_assertion(nostr_pubkey_hex: &str) -> String {
        use jsonwebtoken::{Algorithm, EncodingKey, Header};

        let now = chrono::Utc::now().timestamp();
        let claims = serde_json::json!({
            "iss": TEST_ISSUER,
            "aud": TEST_AUDIENCE,
            "iat": now,
            "exp": now + 600,
            "sub": "test-subject",
            "nostr_pubkey": nostr_pubkey_hex,
        });
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(TEST_KID.to_owned());
        // NIP-FI dedicated assertion type
        header.typ = Some("nip-fi+jwt".to_owned());
        let key =
            EncodingKey::from_ec_pem(TEST_EC_PKCS8_PEM.as_bytes()).expect("valid test EC PEM");
        jsonwebtoken::encode(&header, &claims, &key).expect("sign assertion")
    }

    /// Drive a GET request through `build_router` for the settings path.
    /// Returns `(status, response_headers, body)` — helpers that previously
    /// discarded headers have been updated so callers can assert the full
    /// contract (Content-Type, WWW-Authenticate, etc.).
    async fn settings_get_via_build_router(
        state: Arc<AppState>,
        host: &str,
        path: &str,
        auth_token: &str,
        assertion: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, bytes::Bytes) {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;
        let mut builder = Request::builder()
            .method("GET")
            .uri(path)
            .header("host", host)
            .header("authorization", auth_token);
        if let Some(a) = assertion {
            builder = builder.header(buzz_auth::CLIENT_ATTACHED_HEADER, format!("Bearer {a}"));
        }
        let response = crate::router::build_router(state)
            .oneshot(
                builder
                    .body(axum::body::Body::empty())
                    .expect("build request"),
            )
            .await
            .expect("router oneshot");
        let status = response.status();
        let resp_headers = response.headers().clone();
        let body = to_bytes(response.into_body(), 4096)
            .await
            .unwrap_or_default();
        (status, resp_headers, body)
    }

    /// Drive a POST request through `build_router` for the settings path.
    /// Returns `(status, response_headers, body)`.
    async fn settings_post_via_build_router(
        state: Arc<AppState>,
        host: &str,
        path: &str,
        auth_token: &str,
        body_bytes: &[u8],
        assertion: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, bytes::Bytes) {
        use axum::body::to_bytes;
        use axum::http::Request;
        use tower::ServiceExt;
        let mut builder = Request::builder()
            .method("POST")
            .uri(path)
            .header("host", host)
            .header("authorization", auth_token)
            .header("content-type", "application/json");
        if let Some(a) = assertion {
            builder = builder.header(buzz_auth::CLIENT_ATTACHED_HEADER, format!("Bearer {a}"));
        }
        let response = crate::router::build_router(state)
            .oneshot(
                builder
                    .body(axum::body::Body::from(body_bytes.to_vec()))
                    .expect("build request"),
            )
            .await
            .expect("router oneshot");
        let status = response.status();
        let resp_headers = response.headers().clone();
        let body = to_bytes(response.into_body(), 4096)
            .await
            .unwrap_or_default();
        (status, resp_headers, body)
    }

    fn nip98_token_for_method(keys: &Keys, url: &str, method: &str, body: Option<&[u8]>) -> String {
        use sha2::{Digest, Sha256};
        let mut tags = vec![
            Tag::parse(["u", url]).expect("u tag"),
            Tag::parse(["method", method]).expect("method tag"),
            Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).expect("nonce tag"),
        ];
        if let Some(b) = body {
            let hex = hex::encode(Sha256::digest(b));
            tags.push(Tag::parse(["payload", &hex]).expect("payload tag"));
        }
        let event = EventBuilder::new(Kind::Custom(27235), "")
            .tags(tags)
            .sign_with_keys(keys)
            .expect("sign NIP-98 event");
        format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event).unwrap())
        )
    }

    // ── Settings via build_router: Enforce + valid-assertion-key-A + NIP-98-key-B → 403 ──
    //
    // The assertion claims key-A (`nostr_pubkey = pubkey_a`).  The NIP-98 is
    // signed by key-B.  `admit_nip_fi_http` Step 6 (key pairing) fires → 403
    // authorization_denied.
    //
    // Falsifying mutation: remove the key-pairing check in `admit_nip_fi_http`
    // (the `Some(k) if k == proven_pubkey` match arm).  The admission succeeds
    // → the handler returns a non-403 response (404 for a missing repo) →
    // this test's `assert_eq(403)` fires.
    #[test]
    #[ignore = "requires Postgres"]
    fn settings_build_router_enforce_key_mismatch_denied_403() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(enforce_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-settings-pairing-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let key_a = Keys::generate();
        let key_b = Keys::generate();

        // Assertion claims key-A.
        let assertion = mint_assertion(&key_a.public_key().to_hex());
        // NIP-98 signed by key-B.
        let path = format!(
            "/git/{}/test-repo/default-branch",
            key_a.public_key().to_hex()
        );
        let url = format!("http://{host}{path}");
        let auth = nip98_get_token(&key_b, &url);

        let (status, resp_headers, body) = rt.block_on(settings_get_via_build_router(
            state,
            &host,
            &path,
            &auth,
            Some(&assertion),
        ));

        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "NIP-FI Enforce: assertion-for-A + NIP-98-for-B must deny 403 authorization_denied \
             [FI-INV-05]. Falsifying mutation: remove key-pairing check in admit_nip_fi_http → \
             admission succeeds → non-403 response."
        );
        assert_eq!(
            body.as_ref(),
            b"authorization denied\n",
            "key mismatch denial MUST produce authorization_denied body bytes"
        );
        assert_eq!(
            resp_headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
            "text/plain; charset=utf-8",
            "key mismatch 403 Content-Type MUST be text/plain; charset=utf-8."
        );
        assert!(
            resp_headers.get("www-authenticate").is_none(),
            "key mismatch 403 MUST NOT carry WWW-Authenticate."
        );
    }

    // ── Settings via build_router: Enforce + same-key assertion + NIP-98 → not-403 ──
    //
    // Positive control: assertion and NIP-98 both prove the same key → key
    // pairing passes.  The handler proceeds to the repository lookup → 404
    // (no such repo) or 200.  Either way, NOT 403 authorization_denied.
    //
    // Without this positive control an always-denying implementation would
    // satisfy the negative tests above while being broken.
    #[test]
    #[ignore = "requires Postgres"]
    fn settings_build_router_enforce_same_key_not_denied() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(enforce_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-settings-samekey-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let key = Keys::generate();

        // Assertion claims the same key that signs the NIP-98.
        let assertion = mint_assertion(&key.public_key().to_hex());
        let path = format!(
            "/git/{}/test-repo/default-branch",
            key.public_key().to_hex()
        );
        let url = format!("http://{host}{path}");
        let auth = nip98_get_token(&key, &url);

        let (status, _resp_headers, body) = rt.block_on(settings_get_via_build_router(
            state,
            &host,
            &path,
            &auth,
            Some(&assertion),
        ));

        // Admission passes → handler proceeds to repo lookup → repo does not
        // exist in the test DB → 404.
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "NIP-FI Enforce: same-key assertion + NIP-98 MUST reach handler → 404 \
             (repo does not exist). \
             If 403: key pairing is wrongly denying, or the land refused. \
             If 401: NIP-FI outer guard is wrongly denying a valid assertion. \
             Body: {body:?}"
        );
    }

    // ── Settings via build_router: POST — wrong method (GET token) → 403 ───────
    //
    // A GET NIP-98 token WITH a payload hash matching the POST body (method=GET,
    // payload tag present) on a POST request: method mismatch fails NIP-98 verification.
    // In NIP-FI Enforce mode,
    // `admit_nip_fi_http` maps a present-but-failing NIP-98 to
    // `EvidenceRejected` (403 "evidence rejected\n"), not 401.
    //
    // Falsifying mutation: change `EvidenceRejected` to `MissingEvidence` in
    // `admit_nip_fi_http` → returns 401 → assertion fires.
    #[test]
    #[ignore = "requires Postgres"]
    fn settings_build_router_enforce_post_wrong_method_is_403() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(enforce_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-settings-post-wrong-method-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let key = Keys::generate();
        let assertion = mint_assertion(&key.public_key().to_hex());
        let path = format!(
            "/git/{}/test-repo/default-branch",
            key.public_key().to_hex()
        );
        let url = format!("http://{host}{path}");

        // GET token WITH the correct POST body hash: Authorization header IS
        // present, payload tag exists (passes bridge.rs require_payload check),
        // but method=GET on a POST request fails NIP-98 method verification →
        // EvidenceRejected (403). Using nip98_get_token (no payload tag) would
        // have the token rejected earlier (missing-payload at bridge.rs:125-137)
        // before method validation runs.
        let post_body = b"{\"branch\":\"main\",\"expected_manifest\":\"abc\"}";
        let get_token = nip98_token_for_method(&key, &url, "GET", Some(post_body));

        let (status, resp_headers, body) = rt.block_on(settings_post_via_build_router(
            state,
            &host,
            &path,
            &get_token,
            post_body,
            Some(&assertion),
        ));

        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "NIP-FI Enforce: GET token on a POST settings request must deny 403 EvidenceRejected \
             (present but invalid Authorization → EvidenceRejected, not MissingEvidence). \
             Falsifying mutation: flip the DenialClass mapping for present-but-failing NIP-98 \
             to MissingEvidence → 401 → assertion fires."
        );
        assert_eq!(
            body.as_ref(),
            b"evidence rejected\n",
            "EvidenceRejected body must be exact contract bytes"
        );
        assert_eq!(
            resp_headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
            "text/plain; charset=utf-8",
            "EvidenceRejected 403 Content-Type MUST be text/plain; charset=utf-8."
        );
        assert!(
            resp_headers.get("www-authenticate").is_none(),
            "EvidenceRejected 403 MUST NOT carry WWW-Authenticate."
        );
    }

    // ── Settings via build_router: POST — correct method, no payload tag → 403 ─
    //
    // A POST NIP-98 token without a payload tag is present but invalid
    // (settings POST requires a hash-bound body per NIP-FI.md:619-637).
    // In Enforce mode, present-but-failing NIP-98 → EvidenceRejected (403).
    //
    // Falsifying mutation: set `require_payload = false` in `authenticate()`
    // for POST → payload-tag check skipped → NIP-98 succeeds → non-403 status.
    #[test]
    #[ignore = "requires Postgres"]
    fn settings_build_router_enforce_post_missing_payload_tag_is_403() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(enforce_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-settings-post-no-payload-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let key = Keys::generate();
        let assertion = mint_assertion(&key.public_key().to_hex());
        let path = format!(
            "/git/{}/test-repo/default-branch",
            key.public_key().to_hex()
        );
        let url = format!("http://{host}{path}");

        // POST token with correct method but no payload tag: settings handler
        // requires a hash-bound body; missing tag → NIP-98 fails → 403.
        let post_token_no_payload = nip98_token_for_method(&key, &url, "POST", None);
        let post_body = b"{\"branch\":\"main\",\"expected_manifest\":\"abc\"}";

        let (status, resp_headers, body) = rt.block_on(settings_post_via_build_router(
            state,
            &host,
            &path,
            &post_token_no_payload,
            post_body,
            Some(&assertion),
        ));

        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "NIP-FI Enforce: POST token without payload tag must deny 403 EvidenceRejected \
             (present but missing payload tag → NIP-98 failure → EvidenceRejected). \
             Falsifying mutation: remove require_payload=true from authenticate() → tag \
             check skipped → different status."
        );
        assert_eq!(
            body.as_ref(),
            b"evidence rejected\n",
            "EvidenceRejected body must be exact contract bytes"
        );
        assert_eq!(
            resp_headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
            "text/plain; charset=utf-8",
            "Missing-payload 403 Content-Type MUST be text/plain; charset=utf-8."
        );
    }

    // ── Settings via build_router: POST — same-key, valid payload → reaches handler ─
    //
    // A correctly signed POST NIP-98 token (method=POST, payload tag matching
    // the body) with a matching assertion passes NIP-FI admission and reaches
    // the handler.  The handler returns a non-NIP-FI error (404 repo not found
    // or similar), proving admission succeeded.
    //
    // Positive control: without this, an always-denying admission implementation
    // could pass all three POST tests above without testing real admission.
    //
    // Falsifying mutation: remove `admit_nip_fi_http_on_state` from
    // `authenticate()` → admission skipped → but request still reaches handler
    // (non-denial result), so the positive control would not fire.  Combined
    // with the negative controls above, the full set distinguishes correct
    // admission from both always-deny and always-admit implementations.
    #[test]
    #[ignore = "requires Postgres"]
    fn settings_build_router_enforce_post_same_key_valid_payload_reaches_handler() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(enforce_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-settings-post-ok-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let key = Keys::generate();
        let assertion = mint_assertion(&key.public_key().to_hex());
        let path = format!(
            "/git/{}/test-repo/default-branch",
            key.public_key().to_hex()
        );
        let url = format!("http://{host}{path}");
        let post_body = b"{\"branch\":\"main\",\"expected_manifest\":\"abc\"}";

        // Correct POST token: method=POST + payload tag hash-bound to the body.
        let post_token = nip98_token_for_method(&key, &url, "POST", Some(post_body));

        let (status, _resp_headers, _body) = rt.block_on(settings_post_via_build_router(
            state,
            &host,
            &path,
            &post_token,
            post_body,
            Some(&assertion),
        ));

        // Admission passes; handler reaches `authorize_git_read` which returns
        // 404 (no repo in this fresh community).  NIP-FI denial codes are 401/403,
        // not 404 — so 404 proves the NIP-FI gate passed and the handler ran.
        //
        // Note: quota checking (`enforce_http_admission`) follows NIP-FI admission
        // at settings.rs:204-206.  A 503 from Redis/quota outage would follow
        // admission, not precede it — but Redis availability is verified by the
        // non-503 assertion below.
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "NIP-FI Enforce: same-key valid POST token MUST reach the handler and return 404 \
             (repo not found in fresh community). \
             401 = NIP-FI admission blocked; 403 = key pairing failed; \
             either means admission did not pass. \
             Falsifying mutation: make verifier always-deny → 403 instead of 404."
        );
        assert_ne!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "NIP-FI Enforce: same-key valid POST token MUST NOT return 503. \
             503 means quota or Redis outage after NIP-FI admission — \
             ensure Redis is reachable for this test."
        );
    }

    // ── Settings via build_router: Off mode + valid NIP-98 → not blocked ─────
    //
    // Off mode must not apply NIP-FI admission.  A valid NIP-98 GET request
    // (no assertion) reaches the handler and gets a non-NIP-FI result.
    //
    // Falsifying mutation: change Off-mode to Enforce → NIP-FI guard fires →
    // 401 MissingEvidence → assertion fires (non-401 expected).
    #[test]
    #[ignore = "requires Postgres"]
    fn settings_build_router_off_mode_valid_nip98_reaches_handler() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(off_state()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-settings-off-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let key = Keys::generate();
        let path = format!(
            "/git/{}/test-repo/default-branch",
            key.public_key().to_hex()
        );
        let url = format!("http://{host}{path}");
        let auth = nip98_get_token(&key, &url);

        let (status, _resp_headers, _body) = rt.block_on(settings_get_via_build_router(
            state, &host, &path, &auth,
            None, // No assertion — Off mode must not require one.
        ));

        // In Off mode: NIP-FI guard does not fire; request reaches handler.
        // The handler returns 404 (no repo in fresh community) — a non-NIP-FI response.
        // 404 proves the request was not blocked by NIP-FI admission.
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "Off mode: a valid NIP-98 GET with no assertion MUST reach the handler and \
             return 404 (repo not found in fresh community). \
             401 means NIP-FI fired (Off mode incorrectly applying active-mode guard). \
             Falsifying mutation: set mode=Enforce → guard fires → 401."
        );
    }

    // ── Settings via build_router: Enforce + POST + key-mismatch → 403 ────────
    //
    // A valid assertion for key-A, but the Authorization header is NIP-98-signed
    // by key-B (different key), is a pairing mismatch.  In NIP-FI Enforce mode,
    // `admit_nip_fi_http` maps `AuthorizationDenied` to 403 `authorization denied\n`.
    //
    // This proves the pairing gate fires BEFORE any repo lookup — the path
    // `/git/{key-B-hex}/test-repo/default-branch` uses key-B as owner, so
    // a mismatch is caught at admission.
    //
    // Falsifying mutation: remove the pairing check from `admit_nip_fi_http` →
    // the request reaches the repo-not-found handler → 404 → assertion fires.
    //
    // Complement: the `settings_build_router_enforce_key_mismatch_denied_403`
    // test above covers GET key-mismatch with the GET proof; this covers POST
    // key-mismatch with a payload-bound proof.
    #[test]
    #[ignore = "requires Postgres"]
    fn settings_build_router_enforce_post_key_mismatch_is_403() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(enforce_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-settings-post-mismatch-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        // key_a: the assertion's nostr_pubkey (the "identity" identity).
        // key_b: the NIP-98 signer (different key — mismatch).
        let key_a = Keys::generate();
        let key_b = Keys::generate();
        let assertion = mint_assertion(&key_a.public_key().to_hex());

        // Path uses key_a as owner to make it a plausible repo path.
        let path = format!(
            "/git/{}/test-repo/default-branch",
            key_a.public_key().to_hex()
        );
        let url = format!("http://{host}{path}");
        let post_body = b"{\"branch\":\"main\",\"expected_manifest\":\"abc\"}";

        // key_b signs the NIP-98 token; assertion claims key_a.  Mismatch.
        let post_token = nip98_token_for_method(&key_b, &url, "POST", Some(post_body));

        let (status, resp_headers, body) = rt.block_on(settings_post_via_build_router(
            state,
            &host,
            &path,
            &post_token,
            post_body,
            Some(&assertion),
        ));

        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "Enforce mode POST: key-mismatch (key_b NIP-98 vs key_a assertion) MUST return 403. \
             Falsifying mutation: remove pairing check → request reaches handler → 404."
        );
        assert_eq!(
            body.as_ref(),
            b"authorization denied\n",
            "key-mismatch POST 403 body must be exact 'authorization denied\\n'"
        );
        assert_eq!(
            resp_headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
            "text/plain; charset=utf-8",
            "key-mismatch POST 403 Content-Type must be text/plain; charset=utf-8"
        );
        assert!(
            resp_headers.get("www-authenticate").is_none(),
            "key-mismatch POST 403 MUST NOT carry WWW-Authenticate"
        );
    }

    // ── Settings via build_router: Enforce + POST + wrong payload hash → 403 ─
    //
    // A valid assertion for key-A, NIP-98 signed by key-A (same key), but the
    // NIP-98 token's `payload` tag has a SHA-256 that does NOT match the actual
    // request body.  `admit_nip_fi_http` enforces payload binding and denies with
    // `EvidenceRejected` 403.
    //
    // This proves the payload-hash verification is active independently of key
    // pairing — a wrong hash is caught before any repo lookup.
    //
    // Falsifying mutation: remove payload-hash verification from
    // `make_nip98_closure_for_admission` → wrong hash passes → handler reached
    // → 404 instead of 403 → assertion fires.
    #[test]
    #[ignore = "requires Postgres"]
    fn settings_build_router_enforce_post_wrong_payload_hash_is_403() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(enforce_state_with_verifier()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-settings-post-hash-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let key = Keys::generate();
        let assertion = mint_assertion(&key.public_key().to_hex());

        let path = format!(
            "/git/{}/test-repo/default-branch",
            key.public_key().to_hex()
        );
        let url = format!("http://{host}{path}");
        let actual_body = b"{\"branch\":\"main\",\"expected_manifest\":\"abc\"}";
        let wrong_body = b"{\"branch\":\"wrong-branch\",\"expected_manifest\":\"xyz\"}";

        // Token is signed against wrong_body's hash, but we send actual_body.
        // The token claims the hash of wrong_body, so the payload tag doesn't
        // match actual_body → EvidenceRejected.
        let wrong_hash_token = nip98_token_for_method(&key, &url, "POST", Some(wrong_body));

        let (status, resp_headers, body) = rt.block_on(settings_post_via_build_router(
            state,
            &host,
            &path,
            &wrong_hash_token,
            actual_body,
            Some(&assertion),
        ));

        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "Enforce mode POST: wrong payload hash (token bound to different body) MUST return 403. \
             Falsifying mutation: remove payload-hash check → wrong hash passes → \
             request reaches handler → 404 instead of 403."
        );
        assert_eq!(
            body.as_ref(),
            b"evidence rejected\n",
            "Wrong payload hash 403 body MUST be exact 'evidence rejected\\n'. \
             [FI-TRACE-DENIAL-ORACLE]"
        );
        assert_eq!(
            resp_headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
            "text/plain; charset=utf-8",
            "Wrong payload hash 403 Content-Type MUST be text/plain; charset=utf-8."
        );
        assert!(
            resp_headers.get("www-authenticate").is_none(),
            "Wrong payload hash 403 MUST NOT carry WWW-Authenticate."
        );
    }

    // ── Settings via build_router: Off mode + valid NIP-98 POST → reaches handler ─
    //
    // Off mode must not apply NIP-FI admission on POST.  A valid NIP-98 POST
    // (no assertion) reaches the handler and gets a non-NIP-FI result (404).
    //
    // Falsifying mutation: change Off mode to Enforce → NIP-FI guard fires →
    // 401 MissingEvidence → assertion fires (expected 404).
    #[test]
    #[ignore = "requires Postgres"]
    fn settings_build_router_off_mode_post_reaches_handler() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current_thread runtime");

        let Some(state) = rt.block_on(off_state()) else {
            panic!("local Postgres not reachable");
        };
        let host = format!(
            "nip-fi-settings-off-post-{}.local",
            uuid::Uuid::new_v4().simple()
        );
        rt.block_on(state.db.ensure_configured_community(Scope::Fleet, &host))
            .expect("ensure community");

        let key = Keys::generate();
        let path = format!(
            "/git/{}/test-repo/default-branch",
            key.public_key().to_hex()
        );
        let url = format!("http://{host}{path}");
        let post_body = b"{\"branch\":\"main\",\"expected_manifest\":\"abc\"}";
        let post_token = nip98_token_for_method(&key, &url, "POST", Some(post_body));

        let (status, _resp_headers, _body) = rt.block_on(settings_post_via_build_router(
            state,
            &host,
            &path,
            &post_token,
            post_body,
            None, // No assertion — Off mode must not require one.
        ));

        // In Off mode: NIP-FI guard does not fire → reaches handler → 404 (no repo).
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "Off mode POST: a valid NIP-98 POST with no assertion MUST reach the handler \
             and return 404 (repo not found in fresh community). \
             401 means NIP-FI fired (Off mode incorrectly applying active-mode guard). \
             Falsifying mutation: set mode=Enforce → guard fires → 401."
        );
    }

    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn smart_git_records_the_presented_owner_before_crediting_a_role() {
        use axum::extract::FromRequestParts;
        use buzz_core::channel::MemberRole;
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .unwrap();
            buzz_db::Db::from_pool(pool).migrate().await.unwrap();
        }
        let state = off_state().await.unwrap();
        let host = format!("owner-admission-{}.example", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .unwrap()
            .id;
        let agent = Keys::generate();
        let owner = Keys::generate();
        let creator = Keys::generate();
        state
            .db
            .ensure_user(Scope::Home(community), agent.public_key().as_bytes())
            .await
            .unwrap();
        let channel = uuid::Uuid::new_v4();
        state
            .db
            .create_channel_with_id(
                buzz_db::Scope::Channel(community, channel),
                "owner-admission",
                buzz_db::channel::ChannelType::Stream,
                buzz_db::channel::ChannelVisibility::Open,
                None,
                creator.public_key().as_bytes(),
                None,
            )
            .await
            .unwrap();
        state
            .db
            .add_member(
                buzz_db::Scope::Channel(community, channel),
                agent.public_key().as_bytes(),
                MemberRole::Admin,
                Some(creator.public_key().as_bytes()),
            )
            .await
            .unwrap();
        let path = format!(
            "/git/{}/repo/info/refs?service=git-upload-pack",
            agent.public_key().to_hex()
        );
        let url = format!("http://{host}/git/{}/repo", agent.public_key().to_hex());
        let request = |owner: &Keys| {
            let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap();
            let parts: Vec<String> = serde_json::from_str(&auth).unwrap();
            let event = EventBuilder::new(Kind::Custom(27235), "")
                .tags([
                    Tag::parse(["u", &url]).unwrap(),
                    Tag::parse(["method", "GET"]).unwrap(),
                    Tag::parse(parts).unwrap(),
                ])
                .sign_with_keys(&agent)
                .unwrap();
            let token = format!(
                "Nostr {}",
                base64::engine::general_purpose::STANDARD
                    .encode(serde_json::to_vec(&event).unwrap())
            );
            Request::builder()
                .uri(&path)
                .header("host", &host)
                .header("authorization", token)
                .body(Body::empty())
                .unwrap()
                .into_parts()
                .0
        };
        let authenticated = super::super::super::transport::GitAuth::from_request_parts(
            &mut request(&owner),
            &state,
        )
        .await;
        assert!(
            authenticated.is_ok(),
            "valid signed Git request must reach role authorization"
        );
        let role = super::super::super::authority::credited_role(
            &state.db,
            community,
            channel,
            &super::super::super::land::coordinate(&agent.public_key().to_hex(), "repo"),
            agent.public_key().as_bytes(),
            !state.config.require_relay_membership,
        )
        .await
        .unwrap();
        assert_eq!(
            role,
            Ok(MemberRole::Admin),
            "first presented owner is outside channel; independent admin membership remains"
        );

        // The recorded owner is first-write-wins: a different one is refused.
        let other = Keys::generate();
        let refused = super::super::super::transport::GitAuth::from_request_parts(
            &mut request(&other),
            &state,
        )
        .await;
        let status = refused.err().expect("a second owner is refused").status();
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    #[tokio::test]
    #[ignore = "requires PostgreSQL"]
    async fn a_restricted_land_preserves_owner_admission() {
        use axum::extract::FromRequestParts;
        use buzz_core::channel::MemberRole;
        if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
            let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
                .await
                .unwrap();
            buzz_db::Db::from_pool(pool).migrate().await.unwrap();
        }
        let mut state = off_state().await.unwrap();
        let host = format!("owner-admission-{}.example", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .unwrap()
            .id;
        let agent = Keys::generate();
        let owner = Keys::generate();
        let creator = Keys::generate();
        state
            .db
            .ensure_user(Scope::Home(community), agent.public_key().as_bytes())
            .await
            .unwrap();
        let channel = uuid::Uuid::new_v4();
        state
            .db
            .create_channel_with_id(
                buzz_db::Scope::Channel(community, channel),
                "owner-admission",
                buzz_db::channel::ChannelType::Stream,
                buzz_db::channel::ChannelVisibility::Open,
                None,
                creator.public_key().as_bytes(),
                None,
            )
            .await
            .unwrap();
        state
            .db
            .add_member(
                buzz_db::Scope::Channel(community, channel),
                agent.public_key().as_bytes(),
                MemberRole::Admin,
                Some(creator.public_key().as_bytes()),
            )
            .await
            .unwrap();
        let path = format!(
            "/git/{}/repo/info/refs?service=git-upload-pack",
            agent.public_key().to_hex()
        );
        let url = format!("http://{host}/git/{}/repo", agent.public_key().to_hex());
        let request = |owner: &Keys| {
            let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), "").unwrap();
            let parts: Vec<String> = serde_json::from_str(&auth).unwrap();
            let event = EventBuilder::new(Kind::Custom(27235), "")
                .tags([
                    Tag::parse(["u", &url]).unwrap(),
                    Tag::parse(["method", "GET"]).unwrap(),
                    Tag::parse(parts).unwrap(),
                ])
                .sign_with_keys(&agent)
                .unwrap();
            let token = format!(
                "Nostr {}",
                base64::engine::general_purpose::STANDARD
                    .encode(serde_json::to_vec(&event).unwrap())
            );
            Request::builder()
                .uri(&path)
                .header("host", &host)
                .header("authorization", token)
                .body(Body::empty())
                .unwrap()
                .into_parts()
                .0
        };
        let authenticated = super::super::super::transport::GitAuth::from_request_parts(
            &mut request(&owner),
            &state,
        )
        .await;
        assert!(
            authenticated.is_ok(),
            "valid signed Git request must reach role authorization"
        );
        let role = super::super::super::authority::credited_role(
            &state.db,
            community,
            channel,
            &super::super::super::land::coordinate(&agent.public_key().to_hex(), "repo"),
            agent.public_key().as_bytes(),
            !state.config.require_relay_membership,
        )
        .await
        .unwrap();
        assert_eq!(
            role,
            Ok(MemberRole::Admin),
            "first presented owner is outside channel; independent admin membership remains"
        );

        // The recorded owner is first-write-wins: a different one is refused.
        let other = Keys::generate();
        let refused = super::super::super::transport::GitAuth::from_request_parts(
            &mut request(&other),
            &state,
        )
        .await;
        let status = refused.err().expect("a second owner is refused").status();
        assert_eq!(status, StatusCode::FORBIDDEN);
        state
            .db
            .ensure_user(Scope::Home(community), owner.public_key().as_bytes())
            .await
            .unwrap();
        state
            .db
            .add_member(
                buzz_db::Scope::Channel(community, channel),
                owner.public_key().as_bytes(),
                MemberRole::Admin,
                Some(creator.public_key().as_bytes()),
            )
            .await
            .unwrap();
        let pool = sqlx::PgPool::connect(&crate::test_support::database_url())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1,$2,'member')",
        )
        .bind(community.as_uuid())
        .bind(owner.public_key().to_hex())
        .execute(&pool)
        .await
        .unwrap();
        let config =
            Arc::make_mut(&mut Arc::get_mut(&mut state).expect("fixture owns state").config);
        config.require_relay_membership = true;
        config.allow_nip_oa_auth = true;
        assert!(
            super::super::super::transport::GitAuth::from_request_parts(
                &mut request(&owner),
                &state
            )
            .await
            .is_ok(),
            "owner admits agent on restricted relay"
        );
        let repo = buzz_core::governance::RepoCoordinate {
            owner: agent.public_key().to_hex(),
            name: "repo".into(),
        };
        state
            .db
            .reserve_repo_name(Scope::Home(community), &repo.name, &repo.owner)
            .await
            .unwrap();
        let announcement = EventBuilder::new(Kind::Custom(30617), "")
            .tags([
                Tag::parse(["d", "repo"]).unwrap(),
                Tag::parse(["buzz-channel", &channel.to_string()]).unwrap(),
            ])
            .sign_with_keys(&agent)
            .unwrap();
        state
            .db
            .insert_event(buzz_db::Scope::Home(community), &announcement)
            .await
            .unwrap();
        let guard = buzz_deletion::acquire_serving_write(&state.db, community, "restricted-land")
            .await
            .unwrap();
        let result = super::super::super::land::land(
            &state,
            guard.lease(),
            super::super::super::land::Change {
                kind: "push",
                repo: &repo,
                actor: agent.public_key().as_bytes(),
                seen: None,
                new: "review-manifest",
                updates: &[],
                brought: Some(&[]),
                issuer_until: None,
                virtual_grant: None,
                notice: None,
            },
            async |_tx, authority| {
                assert_eq!(
                    authority.role,
                    Some(MemberRole::Admin),
                    "land must preserve valid owner admission and independent channel role"
                );
                Ok(super::super::super::gate::Decision {
                    verdict: Ok(()),
                    counted: Default::default(),
                    heads: None,
                })
            },
        )
        .await;
        assert!(result.is_ok());
        guard.finish().await.unwrap();
        let principal: Option<String> = sqlx::query_scalar(
            "SELECT detail->>'for' FROM audit_log WHERE community_id = $1 \
             AND action = 'git_landed' AND object_id = $2",
        )
        .bind(community.as_uuid())
        .bind(repo.to_string())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            principal,
            Some(owner.public_key().to_hex()),
            "an agent's receipt names its owner"
        );

        // An admitted agent whose owner leaves the community is credited nothing.
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1,$2,'member')",
        )
        .bind(community.as_uuid())
        .bind(agent.public_key().to_hex())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM relay_members WHERE community_id=$1 AND pubkey=$2")
            .bind(community.as_uuid())
            .bind(owner.public_key().to_hex())
            .execute(&pool)
            .await
            .unwrap();
        let decided = std::sync::atomic::AtomicBool::new(false);
        let guard = buzz_deletion::acquire_serving_write(&state.db, community, "owner-left")
            .await
            .unwrap();
        let _ = super::super::super::land::land(
            &state,
            guard.lease(),
            super::super::super::land::Change {
                kind: "default_branch",
                repo: &repo,
                actor: agent.public_key().as_bytes(),
                seen: Some("review-manifest"),
                new: "owner-left-manifest",
                updates: &[],
                brought: Some(&[]),
                issuer_until: None,
                virtual_grant: None,
                notice: None,
            },
            async |_tx, authority| {
                decided.store(true, std::sync::atomic::Ordering::SeqCst);
                assert_eq!(authority.role, None, "an unadmitted owner admits no agent");
                Ok(super::super::super::gate::Decision {
                    verdict: Ok(()),
                    counted: Default::default(),
                    heads: None,
                })
            },
        )
        .await;
        guard.finish().await.unwrap();
        assert!(decided.into_inner(), "the land must reach its decision");
    }
} // mod postgres_tests

mod external_infra {
    use super::super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use base64::Engine;
    use buzz_core::channel::MemberRole;
    use buzz_db::Scope;
    use nostr::{EventBuilder, Keys, Kind, Tag};
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    struct Fixture {
        state: Arc<AppState>,
        pool: sqlx::PgPool,
        tenant: TenantContext,
        owner: Keys,
        member: Keys,
        maintainer: Keys,
        channel: uuid::Uuid,
        repo: String,
        scratch: tempfile::TempDir,
    }

    impl Fixture {
        async fn new() -> Self {
            let database_url = std::env::var("BUZZ_TEST_DATABASE_URL")
                .expect("explicit isolated BUZZ_TEST_DATABASE_URL");
            let redis_url = std::env::var("BUZZ_TEST_REDIS_URL")
                .expect("explicit isolated BUZZ_TEST_REDIS_URL");
            let endpoint = std::env::var("BUZZ_TEST_S3_ENDPOINT")
                .expect("explicit isolated BUZZ_TEST_S3_ENDPOINT");
            let scratch = tempfile::tempdir().unwrap();
            let mut config = crate::config::Config::for_test(); // [FI-TRACE-ENV-RACE]
            config.database_url = database_url;
            config.redis_url = redis_url;
            config.relay_url = "ws://127.0.0.1".into();
            config.require_relay_membership = false;
            config.git_repo_path = scratch.path().to_path_buf();
            config.git_pack_cache_path = scratch.path().join("cache");
            config.media.s3_endpoint = endpoint;
            config.media.s3_bucket =
                std::env::var("BUZZ_TEST_S3_BUCKET").unwrap_or_else(|_| "buzz-git".into());
            config.media.s3_access_key = "buzz_dev".into();
            config.media.s3_secret_key = "buzz_dev_secret".into();
            let host = format!("settings-{}.example", uuid::Uuid::new_v4().simple());
            let options = config
                .database_url
                .parse::<sqlx::postgres::PgConnectOptions>()
                .unwrap()
                .application_name(&host);
            let pool = sqlx::PgPool::connect_with(options).await.unwrap();
            let db = buzz_db::Db::from_pool(pool.clone());
            // CI provisions schema/schema.sql with pgschema before this suite.
            // Only migration-backed local fixtures own the migration lifecycle.
            if std::env::var("BUZZ_TEST_SCHEMA_MODE").as_deref() != Ok("desired") {
                db.migrate().await.unwrap();
            }
            let redis_pool = buzz_pubsub::redis_connection(&config.redis_url).unwrap();
            let pubsub = Arc::new(
                buzz_pubsub::PubSubManager::new(&config.redis_url, redis_pool.clone())
                    .await
                    .unwrap(),
            );
            let audit = buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(pool.clone()));
            let auth = buzz_auth::AuthService::new();
            let search =
                buzz_search::SearchService::new(buzz_db::SearchStore::from_pool(pool.clone()));
            let workflow = Arc::new(buzz_workflow::WorkflowEngine::new(
                db.clone(),
                buzz_workflow::WorkflowConfig::default(),
            ));
            let media = buzz_media::MediaStorage::new(&config.media).unwrap();
            let (state, _) = AppState::new(
                config,
                db,
                redis_pool,
                audit,
                pubsub,
                auth,
                search,
                workflow,
                Keys::generate(),
                media,
            );
            let state = Arc::new(state);
            let community = state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .unwrap()
                .id;
            let tenant = TenantContext::resolved(community, &host);
            let owner = Keys::generate();
            let member = Keys::generate();
            let maintainer = Keys::generate();
            let channel = uuid::Uuid::new_v4();
            state
                .db
                .ensure_user(Scope::Home(community), owner.public_key().as_bytes())
                .await
                .unwrap();
            state
                .db
                .create_channel_with_id(
                    buzz_db::Scope::Channel(community, channel),
                    &format!("settings-{channel}"),
                    buzz_db::channel::ChannelType::Stream,
                    buzz_db::channel::ChannelVisibility::Open,
                    None,
                    owner.public_key().as_bytes(),
                    None,
                )
                .await
                .unwrap();
            for (key, role) in [
                (&member, MemberRole::Admin),
                (&maintainer, MemberRole::Member),
                (&owner, MemberRole::Owner),
            ] {
                state
                    .db
                    .ensure_user(Scope::Home(community), key.public_key().as_bytes())
                    .await
                    .unwrap();
                state
                    .db
                    .add_member(
                        buzz_db::Scope::Channel(community, channel),
                        key.public_key().as_bytes(),
                        role,
                        Some(owner.public_key().as_bytes()),
                    )
                    .await
                    .unwrap();
            }
            let repo = format!("repo-{}", uuid::Uuid::new_v4().simple());
            let announcement = EventBuilder::new(Kind::Custom(30617), "")
                .tags([
                    Tag::parse(["d", &repo]).unwrap(),
                    Tag::parse(["buzz-channel", &channel.to_string()]).unwrap(),
                    Tag::parse(["maintainers", &maintainer.public_key().to_hex()]).unwrap(),
                ])
                .sign_with_keys(&owner)
                .unwrap();
            state
                .db
                .insert_event(buzz_db::Scope::Home(community), &announcement)
                .await
                .unwrap();
            state
                .db
                .reserve_repo_name(Scope::Home(community), &repo, &owner.public_key().to_hex())
                .await
                .unwrap();
            let f = Self {
                state,
                pool,
                tenant,
                owner,
                member,
                maintainer,
                channel,
                repo,
                scratch,
            };
            f.seed_git().await;
            f
        }

        fn path(&self) -> String {
            format!(
                "/git/{}/{}/default-branch",
                self.owner.public_key().to_hex(),
                self.repo
            )
        }

        async fn snapshot(&self) -> DefaultBranchSnapshot {
            DefaultBranchSnapshot::load(
                &self.state,
                &self.tenant,
                crate::api::git::land::coordinate(&self.owner.public_key().to_hex(), &self.repo),
            )
            .await
            .unwrap()
        }

        /// Set the default branch from `snapshot` as the owner, below the
        /// HTTP route, so a test can hold a stale snapshot.
        async fn set_from(
            &self,
            snapshot: DefaultBranchSnapshot,
            request: SetDefaultBranch,
        ) -> Result<(DefaultBranchSnapshot, bool), Response> {
            let serving_write = buzz_deletion::acquire_serving_write(
                &self.state.db,
                self.tenant.community(),
                "git_default_branch_test",
            )
            .await
            .unwrap();
            let result = snapshot
                .set(
                    &self.state,
                    &serving_write,
                    &self.owner.public_key().to_bytes(),
                    None,
                    None,
                    request,
                )
                .await;
            serving_write.finish().await.unwrap();
            result
        }

        async fn seed_git(&self) {
            let source = self.scratch.path().join("source");
            std::fs::create_dir(&source).unwrap();
            git(&source, &["init", "--initial-branch=legacy"]).await;
            git(&source, &["config", "user.name", "Git settings test"]).await;
            git(
                &source,
                &["config", "user.email", "git-settings@example.invalid"],
            )
            .await;
            git(&source, &["commit", "--allow-empty", "-m", "legacy"]).await;
            git(&source, &["branch", "main"]).await;
            git(&source, &["checkout", "main"]).await;
            std::fs::write(source.join("main.txt"), b"selected branch\n").unwrap();
            git(&source, &["add", "main.txt"]).await;
            git(&source, &["commit", "-m", "main"]).await;
            git(&source, &["checkout", "legacy"]).await;
            super::super::super::cas_publish::cas_publish(
                &self.state.git_store,
                &self.tenant,
                &source,
                &self.owner.public_key().to_hex(),
                &self.repo,
                &super::super::super::cas_publish::ParentState::fresh(),
                &super::super::super::cas_publish::snapshot_workspace(&source)
                    .await
                    .unwrap(),
                limits(0),
            )
            .await
            .unwrap();
        }

        async fn call(
            &self,
            key: &Keys,
            body: Option<Value>,
            tag: Option<&str>,
        ) -> (StatusCode, Value) {
            let body = body.map(|value| value.to_string());
            let method = if body.is_some() { "POST" } else { "GET" };
            let path = self.path();
            let token = token(
                key,
                method,
                &format!("http://{}{path}", self.tenant.host()),
                body.as_deref(),
            );
            let mut request = Request::builder()
                .method(method)
                .uri(&path)
                .header("host", self.tenant.host())
                .header("authorization", token);
            if let Some(tag) = tag {
                request = request.header("x-auth-tag", tag);
            }
            let request = request.body(Body::from(body.unwrap_or_default())).unwrap();
            response(
                super::super::super::transport::git_router(self.state.clone())
                    .oneshot(request)
                    .await
                    .unwrap(),
            )
            .await
        }

        async fn set(&self, key: &Keys, branch: &str, tag: Option<&str>) -> (StatusCode, Value) {
            let digest = self.snapshot().await.digest;
            self.call(
                key,
                Some(json!({"branch": branch, "expected_manifest": digest})),
                tag,
            )
            .await
        }

        /// Push what `push` holds through the land, as the owner, as
        /// receive-pack's finalize does.
        async fn land_push(
            &self,
            push: &super::super::super::hydrate::HydratedRepo,
            parent: &super::super::super::cas_publish::ParentState,
        ) -> super::super::super::land::Verdict {
            self.land_push_as(&self.owner, push, parent).await
        }

        /// As `land_push`, as `pusher`, judged as receive-pack judges.
        async fn land_push_as(
            &self,
            pusher: &Keys,
            push: &super::super::super::hydrate::HydratedRepo,
            parent: &super::super::super::cas_publish::ParentState,
        ) -> super::super::super::land::Verdict {
            self.land_push_by(pusher, push, parent, None).await
        }

        /// As `land_push_as`, admitted by an assertion lapsing at
        /// `issuer_until` (enforce mode) when it is set.
        async fn land_push_by(
            &self,
            pusher: &Keys,
            push: &super::super::super::hydrate::HydratedRepo,
            parent: &super::super::super::cas_publish::ParentState,
            issuer_until: Option<chrono::DateTime<chrono::Utc>>,
        ) -> super::super::super::land::Verdict {
            self.land_push_with(pusher, push, parent, issuer_until, true)
                .await
                .0
        }

        /// As `land_push_by`, writing the cache after a land only when
        /// `cache`, as a land whose post-commit cache write failed does not.
        /// Returns the verdict and the manifest it landed.
        async fn land_push_with(
            &self,
            pusher: &Keys,
            push: &super::super::super::hydrate::HydratedRepo,
            parent: &super::super::super::cas_publish::ParentState,
            issuer_until: Option<chrono::DateTime<chrono::Utc>>,
            cache: bool,
        ) -> (super::super::super::land::Verdict, String) {
            let workspace = super::super::super::cas_publish::snapshot_workspace(push.path())
                .await
                .unwrap();
            let prepared = super::super::super::cas_publish::prepare_publish(
                &self.state.git_store,
                push.path(),
                parent,
                &workspace,
                limits(push.hydrated_bytes()),
            )
            .await
            .unwrap();
            let updates = super::super::super::land::ref_updates(
                push.path(),
                &parent.parent.refs,
                &workspace.refs,
            )
            .await;
            let scan =
                super::super::super::scan::push(push.path(), &parent.parent.refs, &workspace.refs)
                    .await;
            let serving_write = buzz_deletion::acquire_serving_write(
                &self.state.db,
                self.tenant.community(),
                "git_publish_test",
            )
            .await
            .unwrap();
            let repo = super::super::super::land::coordinate(
                &self.owner.public_key().to_hex(),
                &self.repo,
            );
            let brought = super::super::super::introducers::read(
                push.path(),
                &parent.parent.refs,
                &workspace.refs,
                &updates,
            )
            .await
            .unwrap();
            let pusher = pusher.public_key().to_bytes();
            let verdict = super::super::super::land::land(
                &self.state,
                serving_write.lease(),
                super::super::super::land::Change {
                    kind: "push",
                    repo: &repo,
                    actor: &pusher,
                    seen: parent.parent_digest.as_deref(),
                    new: prepared.digest(),
                    updates: &updates,
                    brought: brought.brought.as_deref(),
                    issuer_until,
                    virtual_grant: None,
                    notice: Some(super::super::super::land::Notice {
                        tenant: &self.tenant,
                        manifest: prepared.manifest(),
                    }),
                },
                async |tx, authority| {
                    super::super::super::gate::push(
                        tx,
                        authority,
                        &repo,
                        &pusher,
                        &updates,
                        brought.per_ref.as_deref(),
                        scan.verdict,
                        issuer_until.is_some(),
                    )
                    .await
                },
            )
            .await
            .unwrap();
            if cache && verdict == super::super::super::land::Verdict::Landed {
                super::super::super::land::write_cache(
                    &serving_write,
                    &self.state.git_store,
                    &self.tenant,
                    &repo,
                    parent.if_match.as_ref(),
                    prepared.digest(),
                )
                .await;
            }
            serving_write.finish().await.unwrap();
            (verdict, prepared.digest().to_owned())
        }

        /// Publish `body` for `document` as `signer`, through ingest; the
        /// relay-authored head it installed.
        async fn govern(
            &self,
            signer: &Keys,
            document: &str,
            expected: &buzz_core::governance::ExpectedHead,
            body: &str,
        ) -> nostr::EventId {
            let event = buzz_core::governance::command_builder(
                *self.tenant.community().as_uuid(),
                &document.parse().unwrap(),
                expected,
                body,
            )
            .unwrap()
            .sign_with_keys(signer)
            .unwrap();
            let auth = crate::handlers::ingest::IngestAuth::Http {
                pubkey: signer.public_key(),
                scopes: vec![buzz_auth::Scope::ReposWrite],
                auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
                issuer: None,
            };
            crate::handlers::ingest::ingest_event(&self.state, &self.tenant, event, auth)
                .await
                .unwrap_or_else(|e| panic!("{document}: {e:?}"));
            let head: String = sqlx::query_scalar(
                "SELECT detail->'state'->>'id' FROM audit_log WHERE community_id=$1 \
                 AND action='governance_changed' AND detail->>'document'=$2 ORDER BY seq DESC LIMIT 1",
            )
            .bind(self.tenant.community().as_uuid())
            .bind(document)
            .fetch_one(&self.pool)
            .await
            .unwrap();
            nostr::EventId::from_hex(&head).unwrap()
        }

        /// Publish the community's floor, as its admin, so grants can be
        /// issued under its lifetime cap. Returns its head.
        async fn floor(&self) -> nostr::EventId {
            let admin = self.owner.public_key().to_hex();
            sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'admin') ON CONFLICT (community_id,pubkey) DO UPDATE SET role='admin'")
                .bind(self.tenant.community().as_uuid()).bind(&admin).execute(&self.pool).await.unwrap();
            self.govern(
                &self.owner,
                "floor",
                &buzz_core::governance::ExpectedHead::Absent,
                r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{},"max_grant_seconds":3600}}"#,
            )
            .await
        }

        /// Record `owner`'s grant of `level` to `agent` on the fixture repo,
        /// lapsing `seconds` from now. Returns its ID.
        async fn grant(&self, owner: &Keys, agent: &Keys, level: &str, seconds: i64) -> String {
            super::super::super::authority::test_grants::give(
                &self.pool,
                self.tenant.community(),
                owner.public_key().as_bytes(),
                agent.public_key().as_bytes(),
                Some(&super::super::super::land::coordinate(
                    &self.owner.public_key().to_hex(),
                    &self.repo,
                )),
                level,
                Some(seconds),
            )
            .await
        }

        async fn revoke(&self, id: &str) {
            super::super::super::authority::test_grants::revoke(
                &self.pool,
                self.tenant.community(),
                id,
            )
            .await;
        }

        /// The doors of every recorded read of the fixture repo by `key`, in order.
        async fn reads(&self, key: &Keys) -> Vec<String> {
            sqlx::query_scalar(
                "SELECT detail->>'door' FROM audit_log WHERE community_id=$1 \
                 AND action='git_read' AND object_id=$2 AND actor_pubkey=$3 ORDER BY seq",
            )
            .bind(self.tenant.community().as_uuid())
            .bind(
                super::super::super::land::coordinate(
                    &self.owner.public_key().to_hex(),
                    &self.repo,
                )
                .to_string(),
            )
            .bind(key.public_key().to_bytes().to_vec())
            .fetch_all(&self.pool)
            .await
            .unwrap()
        }

        /// Ask upload-pack at `host`, as the member, for `tip`: served its
        /// pack exactly when `served`, else refused as not a ref it has.
        async fn assert_served(&self, host: &str, tip: &str, served: bool, label: &str) {
            let owner = self.owner.public_key().to_hex();
            let url = format!("http://{host}/git/{owner}/{}", self.repo);
            let want = format!("want {tip}\n");
            let request = Request::builder()
                .method("POST")
                .uri(format!("/git/{owner}/{}/git-upload-pack", self.repo))
                .header("host", host)
                .header("authorization", token(&self.member, "GET", &url, None))
                .body(Body::from(format!(
                    "{:04x}{want}00000009done\n",
                    want.len() + 4
                )))
                .unwrap();
            let response = super::super::super::transport::git_router(self.state.clone())
                .oneshot(request)
                .await
                .unwrap();
            let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            let shown = String::from_utf8_lossy(&bytes);
            assert_eq!(
                bytes.windows(4).any(|w| w == b"PACK"),
                served,
                "{label}: {shown}"
            );
            if !served {
                assert!(
                    shown.contains(&format!("not our ref {tip}")),
                    "{label}: {shown}"
                );
            }
        }

        /// POST `filter` to the bridge's `/query` as `key`; the status.
        async fn query(&self, key: &Keys, filter: Value) -> StatusCode {
            let body = filter.to_string();
            let url = crate::api::bridge::nip98_expected_url(
                &self.state.config.relay_url,
                &self.tenant,
                "/query",
            );
            let request = Request::builder()
                .method("POST")
                .uri("/query")
                .header("host", self.tenant.host())
                .header("authorization", token(key, "POST", &url, Some(&body)))
                .body(Body::from(body))
                .unwrap();
            crate::router::build_router(self.state.clone())
                .oneshot(request)
                .await
                .unwrap()
                .status()
        }

        async fn add(&self, key: &Keys) {
            self.state
                .db
                .ensure_user(
                    Scope::Home(self.tenant.community()),
                    key.public_key().as_bytes(),
                )
                .await
                .unwrap();
            self.state
                .db
                .add_member(
                    buzz_db::Scope::Channel(self.tenant.community(), self.channel),
                    key.public_key().as_bytes(),
                    MemberRole::Bot,
                    Some(self.owner.public_key().as_bytes()),
                )
                .await
                .unwrap();
        }
    }

    fn limits(parent_hydrated_bytes: u64) -> super::super::super::cas_publish::PublishLimits {
        super::super::super::cas_publish::PublishLimits {
            parent_hydrated_bytes,
            max_pack_bytes: 4 * 1024 * 1024,
            max_repo_bytes: 8 * 1024 * 1024,
        }
    }

    async fn git(path: &std::path::Path, args: &[&str]) -> String {
        let mut command = tokio::process::Command::new("git");
        command.current_dir(path).args(args);
        super::super::super::transport::harden_git_env(&mut command);
        let result = command.output().await.unwrap();
        assert!(
            result.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    }

    fn token(keys: &Keys, method: &str, url: &str, body: Option<&str>) -> String {
        token_with_payload(
            keys,
            method,
            url,
            body.map(|body| Tag::parse(["payload", &hex::encode(Sha256::digest(body))]).unwrap()),
        )
    }

    fn token_with_payload(keys: &Keys, method: &str, url: &str, payload: Option<Tag>) -> String {
        let mut tags = vec![
            Tag::parse(["u", url]).unwrap(),
            Tag::parse(["method", method]).unwrap(),
            Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
        ];
        if let Some(payload) = payload {
            tags.push(payload);
        }
        let event = EventBuilder::new(Kind::Custom(27235), "")
            .tags(tags)
            .sign_with_keys(keys)
            .unwrap();
        format!(
            "Nostr {}",
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event).unwrap())
        )
    }

    const NIP_FI_ISSUER: &str = "https://nip-fi-settings-test.invalid";
    const NIP_FI_AUDIENCE: &str = "https://relay.settings-test.invalid";
    const NIP_FI_KID: &str = "settings-test-key-1";
    // EC P-256 test key (PKCS#8 PEM) + matching public JWK.
    const NIP_FI_EC_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgcnxDM4EiirH9dHUE\nWZc759TX4s5PAn8kO5ovXSnGxCWhRANCAARFb6ZnsfkqOOXyEhj3KBQphGKF4vTa\nzhebbavbZ1ZoklqkF1cGg+jTO7rONAVEzXvXUWtV6CdDV+rybiVmFP2w\n-----END PRIVATE KEY-----\n"; // sadscan:disable np.pem.1 kingfisher.privkey.2 -- unchanged public ES256 test fixture
    const NIP_FI_JWK_X: &str = "RW-mZ7H5Kjjl8hIY9ygUKYRiheL02s4Xm22r22dWaJI";
    const NIP_FI_JWK_Y: &str = "WqQXVwaD6NM7us40BUTNe9dRa1XoJ0NX6vJuJWYU_bA";

    /// `state` in NIP-FI `mode`, verifying assertions from [`mint`].
    fn nip_fi_state(state: &Arc<AppState>, mode: buzz_auth::NipFiMode) -> Arc<AppState> {
        use buzz_auth::{
            AssertionKeySet, FederatedAssertionVerifier, FreshnessClass, IssuerPolicy,
            IssuerRegistry, StaticIssuerKeySource, TokenClass,
        };
        let jwks: jsonwebtoken::jwk::JwkSet = serde_json::from_value(json!({
            "keys": [{
                "kty": "EC", "crv": "P-256", "use": "sig", "alg": "ES256",
                "kid": NIP_FI_KID, "x": NIP_FI_JWK_X, "y": NIP_FI_JWK_Y
            }]
        }))
        .unwrap();
        let hard_deadline = chrono::Utc::now() + chrono::Duration::seconds(3600);
        let key_set =
            AssertionKeySet::new_for_test(NIP_FI_ISSUER.to_owned(), 1, jwks, hard_deadline)
                .unwrap();
        let jwks_contract = buzz_auth::JwksSourceContract::new(
            format!("{NIP_FI_ISSUER}/.well-known/jwks.json"),
            300,
            3600,
        )
        .unwrap();
        let policy = IssuerPolicy::new(
            NIP_FI_ISSUER.to_owned(),
            vec![NIP_FI_AUDIENCE.to_owned()],
            TokenClass::DedicatedNipFi,
            FreshnessClass::OfflineJwt,
            vec![jsonwebtoken::Algorithm::ES256],
            60,
            3600,
            None,
            jwks_contract,
        )
        .unwrap();
        let mut registry = IssuerRegistry::new();
        registry.insert(policy);
        let mut state = (**state).clone();
        let config = Arc::make_mut(&mut state.config);
        config.nip_fi.mode = mode;
        config.nip_fi.communities = crate::nip_fi_core::test_support::any_host(NIP_FI_AUDIENCE);
        state.nip_fi_verifier = Some(Arc::new(FederatedAssertionVerifier::new(
            registry,
            StaticIssuerKeySource::new([key_set]),
        )));
        Arc::new(state)
    }

    /// An assertion for `pubkey_hex` lapsing at `exp`: a person's, or with
    /// `owner`, an agent's.
    fn mint(pubkey_hex: &str, owner: Option<&str>, exp: i64) -> String {
        use jsonwebtoken::{Algorithm, EncodingKey, Header};
        let mut claims = json!({
            "iss": NIP_FI_ISSUER,
            "aud": NIP_FI_AUDIENCE,
            "iat": chrono::Utc::now().timestamp(),
            "exp": exp,
            "sub": format!("subject-{pubkey_hex}"),
            "nostr_pubkey": pubkey_hex,
        });
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(NIP_FI_KID.to_owned());
        header.typ = Some("nip-fi+jwt".to_owned());
        if let Some(owner) = owner {
            claims["nostr_owner_pubkey"] = owner.into();
            header.typ = Some("nip-fi-agent+jwt".to_owned());
        }
        let key = EncodingKey::from_ec_pem(NIP_FI_EC_PEM.as_bytes()).unwrap();
        jsonwebtoken::encode(&header, &claims, &key).unwrap()
    }

    /// Wait until the wall clock is past `exp`, a JWT `exp` in seconds.
    async fn outlive(exp: i64) {
        let left = exp * 1000 - chrono::Utc::now().timestamp_millis() + 200;
        if left > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(left as u64)).await;
        }
    }

    async fn response(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| json!({"error": String::from_utf8_lossy(&bytes)})),
        )
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn default_branch_route_permissions_and_protocol() {
        let f = Fixture::new().await;
        let before = f.snapshot().await;
        assert_eq!(
            f.call(&f.member, None, None).await.1["head"],
            "refs/heads/legacy"
        );
        assert_eq!(
            f.set(&f.maintainer, "main", None).await.0,
            StatusCode::FORBIDDEN,
            "being named in the announcement grants nothing; members do not manage"
        );
        assert_eq!(
            f.set(&Keys::generate(), "main", None).await.0,
            StatusCode::NOT_FOUND
        );
        for branch in [
            "",
            "absent",
            "../main",
            "refs/heads/main",
            "main.lock",
            "bad\nref",
            "main/",
            "-main",
            ".main",
        ] {
            assert_eq!(
                f.set(&f.owner, branch, None).await.0,
                StatusCode::BAD_REQUEST,
                "{branch:?}"
            );
        }
        assert_eq!(
            f.snapshot().await.digest,
            before.digest,
            "denials do not write"
        );
        let result = f.set(&f.member, "main", None).await;
        assert_eq!(
            result.0,
            StatusCode::OK,
            "channel admins manage: {result:?}"
        );
        assert_eq!(result.1["changed"], true);
        let after = f.snapshot().await;
        assert_eq!(after.manifest.head, "refs/heads/main");
        assert_eq!(after.manifest.refs, before.manifest.refs);
        assert_eq!(after.manifest.packs, before.manifest.packs);
        assert_eq!(after.manifest.parent.as_ref(), Some(&before.digest));
        let result = f.set(&f.owner, "main", None).await;
        assert_eq!(result.0, StatusCode::OK);
        assert_eq!(result.1["changed"], false);
        assert_eq!(f.snapshot().await.digest, after.digest);
        assert_eq!(
            f.call(
                &f.owner,
                Some(json!({"branch":"legacy", "expected_manifest": before.digest})),
                None
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
        let notification_query = buzz_db::EventQuery {
            kinds: Some(vec![30618]),
            d_tag: Some(f.repo.clone()),
            global_only: true,
            ..buzz_db::EventQuery::for_community(f.tenant.community())
        };
        let events = f
            .state
            .db
            .query_events(notification_query.scope(), &notification_query)
            .await
            .unwrap();
        let event_ids: Vec<_> = events.iter().map(|e| e.event.id).collect();
        assert!(
            events.iter().any(|e| e
                .event
                .tags
                .iter()
                .any(|t| t.as_slice() == ["HEAD", "ref: refs/heads/main"])),
            "committed default notification: {events:?}"
        );

        // Strict credentials: each mutated property must be rejected at the real route.
        let body = json!({"branch":"legacy", "expected_manifest": after.digest}).to_string();
        let path = f.path();
        let url = format!("http://{}{path}", f.tenant.host());
        let requests = [
            token_with_payload(
                &f.owner,
                "POST",
                &url,
                Some(Tag::parse(["payload"]).unwrap()),
            ),
            token_with_payload(
                &f.owner,
                "POST",
                &url,
                Some(Tag::parse(["payload", ""]).unwrap()),
            ),
            token(&f.owner, "GET", &url, Some(&body)),
            token(&f.owner, "POST", &url, None),
            token(&f.owner, "POST", &url, Some("{}")),
            token(
                &f.owner,
                "POST",
                &url.replace(f.tenant.host(), "other.example"),
                Some(&body),
            ),
            token(
                &f.owner,
                "GET",
                url.trim_end_matches("/default-branch"),
                None,
            ),
        ];
        for token in requests {
            let request = Request::builder()
                .method("POST")
                .uri(&path)
                .header("host", f.tenant.host())
                .header("authorization", token)
                .body(Body::from(body.clone()))
                .unwrap();
            let status = super::super::super::transport::git_router(f.state.clone())
                .oneshot(request)
                .await
                .unwrap()
                .status();
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(
                f.snapshot().await.digest,
                after.digest,
                "auth denial changed pointer"
            );
            let denied_events = f
                .state
                .db
                .query_events(notification_query.scope(), &notification_query)
                .await
                .unwrap();
            assert_eq!(
                denied_events.iter().map(|e| e.event.id).collect::<Vec<_>>(),
                event_ids,
                "auth denial published kind:30618"
            );
        }
        let reusable = token(&f.owner, "GET", &url, None);
        for expected in [StatusCode::OK, StatusCode::UNAUTHORIZED] {
            let request = Request::builder()
                .uri(&path)
                .header("host", f.tenant.host())
                .header("authorization", &reusable)
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                super::super::super::transport::git_router(f.state.clone())
                    .oneshot(request)
                    .await
                    .unwrap()
                    .status(),
                expected
            );
        }
        let other_host = format!("other-{}.example", uuid::Uuid::new_v4());
        f.state
            .db
            .ensure_configured_community(Scope::Fleet, &other_host)
            .await
            .unwrap();
        let token = token(&f.owner, "GET", &format!("http://{other_host}{path}"), None);
        let request = Request::builder()
            .uri(&path)
            .header("host", &other_host)
            .header("authorization", token)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            super::super::super::transport::git_router(f.state.clone())
                .oneshot(request)
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn default_branch_owner_attestation_preserves_member_authority() {
        let f = Fixture::new().await;
        // Recording an owner preserves independently held channel authority.
        assert_eq!(f.set(&f.member, "main", None).await.0, StatusCode::OK);
        let unrelated = Keys::generate();
        let tag =
            buzz_sdk::nip_oa::compute_auth_tag(&unrelated, &f.member.public_key(), "").unwrap();
        assert_eq!(
            f.set(&f.member, "legacy", Some(&tag)).await.0,
            StatusCode::OK
        );
        assert_eq!(
            f.set(&f.member, "legacy", None).await.0,
            StatusCode::OK,
            "recorded ownership does not narrow independent membership"
        );
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn default_branch_delegation_and_revocation() {
        let f = Fixture::new().await;
        let community = f.tenant.community();
        let put = |key: &Keys, role| {
            let (state, channel, key, by) = (
                Arc::clone(&f.state),
                f.channel,
                key.public_key(),
                f.owner.public_key(),
            );
            async move {
                state
                    .db
                    .add_member(
                        buzz_db::Scope::Channel(community, channel),
                        key.as_bytes(),
                        role,
                        Some(by.as_bytes()),
                    )
                    .await
                    .unwrap();
            }
        };
        use buzz_core::governance::ExpectedHead;

        // Only the explicit dev label permits a manage grant under this floor.
        let initial = f.floor().await;
        let floor = f.govern(
            &f.owner,
            "floor",
            &ExpectedHead::Event(initial.to_hex()),
            r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{"tier":{"values":["prod","dev"],"default":"prod","max_grant":{"prod":"read"}}},"max_grant_seconds":3600}}"#,
        ).await;
        let repo = super::super::super::land::coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let labels = f
            .govern(
                &f.owner,
                &format!("labels:{repo}"),
                &ExpectedHead::Absent,
                r#"{"version":1,"body":{"type":"labels","values":{"tier":"dev"}}}"#,
            )
            .await;

        // An owner's credential does not lend the owner's authority: a bot
        // writes as a member, and members do not manage.
        let bot = Keys::generate();
        f.add(&bot).await;
        let tag = buzz_sdk::nip_oa::compute_auth_tag(&f.owner, &bot.public_key(), "").unwrap();
        assert_eq!(
            f.set(&bot, "main", Some(&tag)).await.0,
            StatusCode::FORBIDDEN,
            "direct membership reads and pushes, but cannot manage"
        );
        f.grant(&f.owner, &bot, "read", 1800).await;
        assert_eq!(f.set(&bot, "main", None).await.0, StatusCode::FORBIDDEN);
        // Direct admin authority does not need its owner's channel role.
        // Once removed, the same agent relies on capped delegation.
        let agent = Keys::generate();
        f.add(&agent).await;
        put(&agent, MemberRole::Admin).await;
        let tag =
            buzz_sdk::nip_oa::compute_auth_tag(&f.maintainer, &agent.public_key(), "").unwrap();
        assert_eq!(
            f.set(&agent, "main", Some(&tag)).await.0,
            StatusCode::OK,
            "direct admin authority needs no grant"
        );
        f.state
            .db
            .remove_member(
                buzz_db::Scope::Channel(community, f.channel),
                agent.public_key().as_bytes(),
                f.owner.public_key().as_bytes(),
            )
            .await
            .unwrap();
        let manage = f.grant(&f.maintainer, &agent, "manage", 1800).await;
        assert_eq!(
            f.set(&agent, "main", None).await.0,
            StatusCode::FORBIDDEN,
            "its owner is only a member"
        );
        f.revoke(&manage).await;
        let push = f.grant(&f.maintainer, &agent, "push", 1800).await;
        put(&f.maintainer, MemberRole::Owner).await;
        assert_eq!(
            f.set(&agent, "main", None).await.0,
            StatusCode::FORBIDDEN,
            "a push grant does not manage"
        );
        let manage = f.grant(&f.maintainer, &agent, "manage", 1800).await;
        assert_eq!(f.set(&agent, "main", None).await.0, StatusCode::OK);
        let heads: serde_json::Value = sqlx::query_scalar(
            "SELECT detail->'heads' FROM audit_log WHERE community_id = $1 \
             AND action = 'git_landed' ORDER BY seq DESC LIMIT 1",
        )
        .bind(community.as_uuid())
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(heads["floor"], floor.to_hex());
        assert_eq!(heads["labels"], labels.to_hex());
        // Revoking both grants leaves no route, not even a read.
        f.revoke(&manage).await;
        f.revoke(&push).await;
        assert_eq!(
            f.set(&agent, "legacy", None).await.0,
            StatusCode::NOT_FOUND,
            "a revoked grant authorizes nothing"
        );
        // Only the recorded owner's grants count.
        f.grant(&f.owner, &agent, "manage", 1800).await;
        assert_eq!(
            f.set(&agent, "legacy", None).await.0,
            StatusCode::NOT_FOUND,
            "another key's grant to this agent counts for nothing"
        );
        // Presenting another owner is refused at the door.
        let foreign =
            buzz_sdk::nip_oa::compute_auth_tag(&f.owner, &agent.public_key(), "").unwrap();
        assert_eq!(
            f.set(&agent, "legacy", Some(&foreign)).await,
            (
                StatusCode::FORBIDDEN,
                json!({"error": crate::api::relay_members::OWNER_MISMATCH})
            ),
        );
        // Owning the announcer grants nothing.
        assert!(f
            .state
            .db
            .set_agent_owner(
                Scope::Home(community),
                f.owner.public_key().as_bytes(),
                f.member.public_key().as_bytes()
            )
            .await
            .unwrap());
        put(&f.member, MemberRole::Member).await;
        assert_eq!(
            f.set(&f.member, "legacy", None).await.0,
            StatusCode::FORBIDDEN
        );
        // Nor does announcing it: the announcer outside the channel cannot
        // even read.
        f.state
            .db
            .remove_member(
                buzz_db::Scope::Channel(community, f.channel),
                f.owner.public_key().as_bytes(),
                f.owner.public_key().as_bytes(),
            )
            .await
            .unwrap();
        assert_eq!(
            f.set(&f.owner, "legacy", None).await.0,
            StatusCode::NOT_FOUND
        );
        // A durable ban cascades through a presented owner credential even
        // when the signer holds the role itself.
        let ban_tag =
            buzz_sdk::nip_oa::compute_auth_tag(&f.member, &f.maintainer.public_key(), "").unwrap();
        f.state
            .db
            .ban_community_member(
                Scope::Home(community),
                f.member.public_key().as_bytes(),
                f.member.public_key().as_bytes(),
                Some("test"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            f.set(&f.maintainer, "legacy", Some(&ban_tag)).await.0,
            StatusCode::FORBIDDEN
        );
        sqlx::query("UPDATE channels SET archived_at = NOW() WHERE community_id = $1 AND id = $2")
            .bind(community.as_uuid())
            .bind(f.channel)
            .execute(&f.pool)
            .await
            .unwrap();
        assert_eq!(
            f.set(&f.maintainer, "legacy", None).await.0,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn default_branch_push_races_and_fresh_clone() {
        let f = Fixture::new().await;
        let a = f.snapshot().await;
        let b = f.snapshot().await;
        let old_digest = a.digest.clone();
        let (_, changed) = f
            .set_from(
                a,
                SetDefaultBranch {
                    branch: "main".into(),
                    expected_manifest: old_digest.clone(),
                },
            )
            .await
            .unwrap();
        assert!(changed);
        let loser = f
            .set_from(
                b,
                SetDefaultBranch {
                    branch: "legacy".into(),
                    expected_manifest: old_digest,
                },
            )
            .await
            .err()
            .unwrap();
        assert_eq!(
            loser.status(),
            StatusCode::CONFLICT,
            "stale no-op must CAS too"
        );
        // Snapshot a push before the metadata update; it must not restore stale HEAD.
        let options = || super::super::super::hydrate::HydrationOptions {
            pack_cache: &f.state.git_pack_cache,
            scratch_dir: f.scratch.path(),
            max_pack_bytes: 1024 * 1024,
            max_repo_bytes: 2 * 1024 * 1024,
        };
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &f.owner.public_key().to_hex(),
            &f.repo,
            options(),
        )
        .await
        .unwrap();
        assert_eq!(f.set(&f.owner, "legacy", None).await.0, StatusCode::OK);
        assert_eq!(
            f.land_push(&push, &parent).await,
            super::super::super::land::Verdict::Superseded
        );
        // Other direction: a push deletes the candidate after settings loaded it.
        let stale = f.snapshot().await;
        let digest = stale.digest.clone();
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &f.owner.public_key().to_hex(),
            &f.repo,
            options(),
        )
        .await
        .unwrap();
        git(push.path(), &["update-ref", "-d", "refs/heads/main"]).await;
        assert_eq!(
            f.land_push(&push, &parent).await,
            super::super::super::land::Verdict::Landed
        );
        assert_eq!(
            f.set_from(
                stale,
                SetDefaultBranch {
                    branch: "main".into(),
                    expected_manifest: digest
                }
            )
            .await
            .err()
            .unwrap()
            .status(),
            StatusCode::CONFLICT
        );
        assert!(!f
            .snapshot()
            .await
            .manifest
            .refs
            .contains_key("refs/heads/main"));
        // Restore main and add release/v1, then select the non-main branch so
        // Git's initial-branch default cannot mask a lost hydrated HEAD.
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &f.owner.public_key().to_hex(),
            &f.repo,
            options(),
        )
        .await
        .unwrap();
        let main = git(&f.scratch.path().join("source"), &["rev-parse", "main"]).await;
        git(push.path(), &["update-ref", "refs/heads/main", main.trim()]).await;
        git(
            push.path(),
            &["update-ref", "refs/heads/release/v1", main.trim()],
        )
        .await;
        assert_eq!(
            f.land_push(&push, &parent).await,
            super::super::super::land::Verdict::Landed
        );
        assert_eq!(f.set(&f.owner, "release/v1", None).await.0, StatusCode::OK);
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &f.owner.public_key().to_hex(),
            &f.repo,
            options(),
        )
        .await
        .unwrap();
        git(
            push.path(),
            &["update-ref", "refs/heads/later", main.trim()],
        )
        .await;
        assert_eq!(
            f.land_push(&push, &parent).await,
            super::super::super::land::Verdict::Landed
        );
        assert_eq!(f.snapshot().await.manifest.head, "refs/heads/release/v1");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Add a reachable host alias for the same tenant solely in this fixture.
        sqlx::query("UPDATE communities SET host = $1 WHERE id = $2")
            .bind(addr.to_string())
            .bind(f.tenant.community().as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        let router = super::super::super::transport::git_router(f.state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let repo_url = format!(
            "http://{addr}/git/{}/{}",
            f.owner.public_key().to_hex(),
            f.repo
        );
        let auth = format!(
            "http.extraHeader=Authorization: {}",
            token(&f.owner, "GET", &repo_url, None)
        );
        let refs = git(
            f.scratch.path(),
            &["-c", &auth, "ls-remote", "--symref", &repo_url, "HEAD"],
        )
        .await;
        assert!(refs.contains("ref: refs/heads/release/v1\tHEAD"), "{refs}");
        git(
            f.scratch.path(),
            &["-c", &auth, "clone", &repo_url, "clone"],
        )
        .await;
        assert_eq!(
            git(&f.scratch.path().join("clone"), &["symbolic-ref", "HEAD"])
                .await
                .trim(),
            "refs/heads/release/v1"
        );
        assert_eq!(
            std::fs::read(f.scratch.path().join("clone/main.txt")).unwrap(),
            b"selected branch\n"
        );
        server.abort();
    }

    // Simulate a release-two GET followed by release-one POSTs. Only
    // discovery changes. The upload-pack handler is shared by both routers.
    fn next_release_discovery(f: &Fixture) -> axum::Router {
        super::super::super::transport::git_router_with_discovery::<true>(f.state.clone())
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn v2_clients_use_full_clones_during_the_first_rollout() {
        let f = Fixture::new().await;
        f.floor().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        sqlx::query("UPDATE communities SET host = $1 WHERE id = $2")
            .bind(addr.to_string())
            .bind(f.tenant.community().as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        let router = super::super::super::transport::git_router(f.state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let repo_url = format!(
            "http://{addr}/git/{}/{}",
            f.owner.public_key().to_hex(),
            f.repo
        );
        let auth = format!(
            "http.extraHeader=Authorization: {}",
            token(&f.member, "GET", &repo_url, None)
        );
        let root = f.scratch.path();
        let args = ["-c", auth.as_str(), "-c", "protocol.version=2"];
        let refs = git(root, &[&args[..], &["ls-remote", &repo_url]].concat()).await;
        assert!(refs.contains("refs/heads/main"));
        // A v2 offer would require a second request for ls-refs.
        assert_eq!(f.reads(&f.member).await, ["fetch"]);

        git(root, &[&args[..], &["clone", &repo_url, "full"]].concat()).await;
        git(root, &["init", "--bare", "empty.git"]).await;
        let empty = root.join("empty.git");
        git(&empty, &[&args[..], &["fetch", &repo_url, "main"]].concat()).await;
        assert_eq!(
            git(&empty, &["show", "FETCH_HEAD:main.txt"]).await,
            "selected branch\n"
        );

        // No checkout or lazy fetch can hide a missing blob.
        let clone = [
            "clone",
            "--filter=blob:none",
            "--no-checkout",
            &repo_url,
            "fallback",
        ];
        git(root, &[&args[..], &clone].concat()).await;
        server.abort();
        let objects = git(
            &root.join("fallback"),
            &["rev-list", "--objects", "--missing=print", "--all"],
        )
        .await;
        assert!(objects.lines().any(|line| line.ends_with(" main.txt")));
        assert!(
            !objects.lines().any(|line| line.starts_with('?')),
            "{objects}"
        );
    }

    /// Seeds unrecorded-read and archive-drops-record: once governance is in
    /// force, every door that shows the repo records whom it showed it to,
    /// by door, before showing it; a refused read records nothing, and
    /// archiving the channel keeps the record. Ungoverned reads are not
    /// recorded.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn reads_of_a_governed_repo_are_recorded_by_door() {
        let f = Fixture::new().await;
        let stranger = Keys::generate();
        assert_eq!(f.call(&f.member, None, None).await.0, StatusCode::OK);
        assert!(
            f.reads(&f.member).await.is_empty(),
            "ungoverned reads are not recorded"
        );

        f.floor().await;
        assert_eq!(f.call(&f.member, None, None).await.0, StatusCode::OK);
        assert_eq!(f.reads(&f.member).await, ["state"]);
        assert_eq!(f.call(&stranger, None, None).await.0, StatusCode::NOT_FOUND);
        assert!(
            f.reads(&stranger).await.is_empty(),
            "a refused read records nothing"
        );

        // A v2 request that stalls before saying what it asks holds no git
        // subprocess slot and makes no decision while it waits.
        let (polled, wait) = tokio::sync::oneshot::channel::<()>();
        let mut polled = Some(polled);
        let stalled = futures_util::stream::poll_fn(move |_| {
            if let Some(polled) = polled.take() {
                let _ = polled.send(());
            }
            std::task::Poll::<Option<Result<Vec<u8>, std::io::Error>>>::Pending
        });
        let owner = f.owner.public_key().to_hex();
        let url = format!("http://{}/git/{owner}/{}", f.tenant.host(), f.repo);
        let request = Request::builder()
            .method("POST")
            .uri(format!("/git/{owner}/{}/git-upload-pack", f.repo))
            .header("host", f.tenant.host())
            .header("git-protocol", "version=2")
            .header("authorization", token(&f.member, "GET", &url, None))
            .body(Body::from_stream(stalled))
            .unwrap();
        let slots = f.state.git_semaphore.available_permits();
        let pending = tokio::spawn(
            super::super::super::transport::git_router(f.state.clone()).oneshot(request),
        );
        wait.await.unwrap();
        assert_eq!(f.state.git_semaphore.available_permits(), slots);
        assert_eq!(f.reads(&f.member).await, ["state"], "no decision yet");
        pending.abort();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        sqlx::query("UPDATE communities SET host = $1 WHERE id = $2")
            .bind(addr.to_string())
            .bind(f.tenant.community().as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        let router = next_release_discovery(&f);
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let repo_url = format!(
            "http://{addr}/git/{}/{}",
            f.owner.public_key().to_hex(),
            f.repo
        );
        let auth = format!(
            "http.extraHeader=Authorization: {}",
            token(&f.member, "GET", &repo_url, None)
        );
        // Count hydrations on this thread, where the current-thread runtime
        // also runs the server. A refs-only ls-refs bypasses the hydration
        // counter by construction, so pack lookups are counted too. Each
        // snapshot drains the counters: it reads what happened since the last.
        let recorder = metrics_util::debugging::DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _metrics = metrics::set_default_local_recorder(&recorder);
        let hydrated = || {
            let mut counts = (0, 0);
            for (key, .., value) in snapshotter.snapshot().into_vec() {
                let metrics_util::debugging::DebugValue::Counter(n) = value else {
                    continue;
                };
                match key.key().name() {
                    "buzz_git_hydrations_total" => counts.0 += n,
                    "buzz_git_pack_cache_lookups_total" => counts.1 += n,
                    _ => {}
                }
            }
            counts
        };
        let mut expected = vec!["state"];
        // (protocol, command, requests, hydrations). v0: advertisement and
        // pack. v2: capability discovery, ls-refs and pack. Each request has
        // its own authorized read; only a pack hydrates.
        hydrated();
        for (protocol, command, requests, hydrations) in [
            (2, "ls-remote", 2, 0),
            (0, "clone", 2, 1),
            (2, "clone", 3, 1),
        ] {
            let version = format!("protocol.version={protocol}");
            let target = format!("{command}-v{protocol}");
            let mut args = vec!["-c", &auth, "-c", &version, command, &repo_url];
            if command == "clone" {
                args.push(&target);
            }
            git(f.scratch.path(), &args).await;
            let (hydrations_seen, lookups) = hydrated();
            assert_eq!(
                (hydrations_seen, lookups > 0),
                (hydrations, hydrations > 0),
                "{command} v{protocol}: hydrations, and pack lookups"
            );
            expected.extend(std::iter::repeat_n("fetch", requests));
            assert_eq!(f.reads(&f.member).await, expected, "{command} v{protocol}");
        }
        // A tag: v2 discovery lists no refs, so it still hydrates nothing;
        // ls-refs must hydrate, to peel what may be an annotated tag.
        let _ = f.snapshot().await;
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &f.owner.public_key().to_hex(),
            &f.repo,
            super::super::super::hydrate::HydrationOptions {
                pack_cache: &f.state.git_pack_cache,
                scratch_dir: f.scratch.path(),
                max_pack_bytes: 1024 * 1024,
                max_repo_bytes: 2 * 1024 * 1024,
            },
        )
        .await
        .unwrap();
        git(
            push.path(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "tag",
                "-a",
                "-m",
                "v0",
                "v0",
                "refs/heads/main",
            ],
        )
        .await;
        assert_eq!(
            f.land_push(&push, &parent).await,
            super::super::super::land::Verdict::Landed
        );
        hydrated();
        let tags = git(
            f.scratch.path(),
            &[
                "-c",
                &auth,
                "-c",
                "protocol.version=2",
                "ls-remote",
                &repo_url,
            ],
        )
        .await;
        assert!(tags.contains("refs/tags/v0^{}"), "{tags}");
        assert_eq!(hydrated().0, 1, "tagged ls-remote v2: hydrations");
        expected.extend(["fetch", "fetch"]);
        assert_eq!(f.reads(&f.member).await, expected, "tagged ls-remote v2");
        server.abort();

        f.state
            .db
            .archive_channel(buzz_db::Scope::Channel(f.tenant.community(), f.channel))
            .await
            .unwrap();
        assert_eq!(f.reads(&f.member).await, expected);
    }

    /// Pins the documented window: an authorized reader can fetch any object
    /// still in the packs, commits included, by id until compaction. A branch
    /// delete leaves its commit, tree and blob in the manifest's packs, no
    /// longer reachable from any ref, and upload-pack serves each by id.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn objects_a_push_unreferences_stay_fetchable_by_id_until_compaction() {
        let f = Fixture::new().await;
        let _ = f.snapshot().await;
        let source = f.scratch.path().join("source");
        let id = |spec: &'static str| {
            let source = source.clone();
            async move { git(&source, &["rev-parse", spec]).await.trim().to_owned() }
        };
        let (commit, tree, blob) = (
            id("main").await,
            id("main^{tree}").await,
            id("main:main.txt").await,
        );
        let owner = f.owner.public_key().to_hex();
        let hydrate = || {
            super::super::super::hydrate::hydrate_for_write(
                &f.state.git_store,
                &f.tenant,
                &owner,
                &f.repo,
                super::super::super::hydrate::HydrationOptions {
                    pack_cache: &f.state.git_pack_cache,
                    scratch_dir: f.scratch.path(),
                    max_pack_bytes: 1024 * 1024,
                    max_repo_bytes: 2 * 1024 * 1024,
                },
            )
        };
        let (push, parent) = hydrate().await.unwrap();
        git(push.path(), &["update-ref", "-d", "refs/heads/main"]).await;
        assert_eq!(
            f.land_push(&push, &parent).await,
            super::super::super::land::Verdict::Landed
        );
        // Precondition: the published state no longer reaches the objects,
        // and its packs still hold them.
        let (published, _) = hydrate().await.unwrap();
        let reachable = git(published.path(), &["rev-list", "--all", "--objects"]).await;
        for oid in [&commit, &tree, &blob] {
            assert!(!reachable.contains(oid.as_str()), "{oid} is unreferenced");
            git(published.path(), &["cat-file", "-e", oid]).await;
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        sqlx::query("UPDATE communities SET host = $1 WHERE id = $2")
            .bind(addr.to_string())
            .bind(f.tenant.community().as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        let router = next_release_discovery(&f);
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let repo_url = format!("http://{addr}/git/{owner}/{}", f.repo);
        let auth = format!(
            "http.extraHeader=Authorization: {}",
            token(&f.member, "GET", &repo_url, None)
        );
        git(
            f.scratch.path(),
            &[
                "-c",
                &auth,
                "clone",
                "--filter=blob:none",
                "--no-checkout",
                &repo_url,
                "partial",
            ],
        )
        .await;
        let partial = f.scratch.path().join("partial");
        // Each object is absent locally, then fetched by id alone: the blob
        // and the tree by lazy fetch, the commit by `git fetch <id>`.
        for (oid, fetch) in [
            (&blob, vec!["cat-file", "-p"]),
            (&tree, vec!["cat-file", "-p"]),
            (&commit, vec!["fetch", "--no-tags", "origin"]),
        ] {
            let mut local = tokio::process::Command::new("git");
            local.current_dir(&partial).args(["cat-file", "-e", oid]);
            super::super::super::transport::harden_git_env(&mut local);
            local.env("GIT_NO_LAZY_FETCH", "1");
            assert!(!local.status().await.unwrap().success(), "{oid} not local");
            let mut args = vec!["-c", auth.as_str()];
            args.extend(fetch);
            args.push(oid);
            git(&partial, &args).await;
            git(&partial, &["cat-file", "-e", oid]).await;
        }
        assert_eq!(
            git(&partial, &["cat-file", "-p", &blob]).await,
            "selected branch\n"
        );
        server.abort();
    }

    #[derive(Default)]
    struct VecReadTracer(std::sync::Mutex<Vec<buzz_conformance::git_read::ReadStep>>);

    impl buzz_conformance::git_read::ReadTracer for VecReadTracer {
        fn record(&self, step: buzz_conformance::git_read::ReadStep) {
            self.0.lock().unwrap().push(step);
        }
    }

    /// The read doors, end to end on real relay traces: an ungoverned read,
    /// then both discovery services, ls-refs, a full clone, a `blob:none`
    /// and a `tree:0` clone, a deferred blob fetch, filters Git refuses
    /// after the read was authorized (`tree:1`, `blob:limit`), and early
    /// refusals. The relay's `read` steps, with the governed fact and the
    /// committed `git_read` rows read from storage, pass `check_read_trace`;
    /// with any one row missing they fail it.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn governed_read_traces_check_against_the_read_record() {
        use buzz_conformance::git_read::{
            check_read_trace, ReadAction, ReadDoor, ReadOutcome, ReadStep,
        };
        use buzz_conformance::{ActorLabel, CommunityLabel, OpaqueId};
        let mut f = Fixture::new().await;
        let tracer = Arc::new(VecReadTracer::default());
        let mut state = (*f.state).clone();
        state.read_tracer = tracer.clone();
        f.state = Arc::new(state);
        let stranger = Keys::generate();
        let owner = f.owner.public_key().to_hex();
        let coordinate = super::super::super::land::coordinate(&owner, &f.repo);
        let repo = coordinate.to_string();
        let community = CommunityLabel::from_uuid(*f.tenant.community().as_uuid());
        // The governed fact, from storage.
        let (fixture, repo_label) = (&f, &repo);
        let coordinate = &coordinate;
        let governed = move || async move {
            let mut tx = fixture
                .state
                .db
                .begin_event_write_transaction(buzz_db::WriteScope::Community(
                    fixture.tenant.community(),
                ))
                .await
                .unwrap();
            let governed = buzz_db::governance::governed(&mut tx, coordinate)
                .await
                .unwrap();
            tx.rollback().await.unwrap();
            governed.then(|| {
                ReadStep::new(ReadAction::Governed {
                    community,
                    repo: OpaqueId(repo_label.clone()),
                })
            })
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        sqlx::query("UPDATE communities SET host = $1 WHERE id = $2")
            .bind(addr.to_string())
            .bind(f.tenant.community().as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        let router = next_release_discovery(&f);
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let repo_url = format!("http://{addr}/git/{owner}/{}", f.repo);
        let auth = |keys: &Keys| {
            format!(
                "http.extraHeader=Authorization: {}",
                token(keys, "GET", &repo_url, None)
            )
        };
        let member = auth(&f.member);
        // The usual `.git` URL names the same repository and its rows.
        let dot_git_url = format!("{repo_url}.git");
        let dot_git = format!(
            "http.extraHeader=Authorization: {}",
            token(&f.member, "GET", &dot_git_url, None)
        );
        let keep = |trace: &mut Vec<ReadStep>| trace.extend(tracer.0.lock().unwrap().clone());
        let scratch = f.scratch.path();

        // Before governance: served, and recorded nowhere.
        assert!(governed().await.is_none(), "ungoverned before the floor");
        let mut command = tokio::process::Command::new("git");
        command.current_dir(scratch).args([
            "-c",
            &member,
            "-c",
            "protocol.version=2",
            "ls-remote",
            &repo_url,
        ]);
        super::super::super::transport::harden_git_env(&mut command);
        assert!(command.output().await.unwrap().status.success());
        let mut trace = tracer.0.lock().unwrap().drain(..).collect::<Vec<_>>();
        assert!(
            trace.len() == 2
                && trace.iter().all(|step| matches!(
                    step.action,
                    ReadAction::Read {
                        outcome: ReadOutcome::Served,
                        record: None,
                        ..
                    }
                )),
            "ungoverned ls-remote: {trace:?}"
        );
        f.floor().await;
        trace.push(governed().await.expect("governed after the floor"));
        let served = |door, filter: Option<&str>| {
            (door, filter.map(str::to_owned), ReadOutcome::Served, true)
        };
        let refused = |door| (door, None, ReadOutcome::Refused, false);
        use ReadDoor::{InfoRefs, UploadPack};

        for (label, keys, args, ok, expected) in [
            (
                "ls-remote",
                &member,
                vec!["ls-remote", repo_url.as_str()],
                true,
                vec![served(InfoRefs, None), served(UploadPack, None)],
            ),
            (
                "ls-remote .git",
                &dot_git,
                vec!["ls-remote", dot_git_url.as_str()],
                true,
                vec![served(InfoRefs, None), served(UploadPack, None)],
            ),
            (
                "full clone",
                &member,
                vec!["clone", "--no-checkout", repo_url.as_str(), "full"],
                true,
                vec![
                    served(InfoRefs, None),
                    served(UploadPack, None),
                    served(UploadPack, None),
                ],
            ),
            (
                "filtered clone",
                &member,
                vec![
                    "clone",
                    "--filter=blob:none",
                    "--no-checkout",
                    repo_url.as_str(),
                    "partial",
                ],
                true,
                vec![
                    served(InfoRefs, None),
                    served(UploadPack, None),
                    served(UploadPack, Some("blob:none")),
                ],
            ),
            (
                "tree:0 clone",
                &member,
                vec![
                    "clone",
                    "--filter=tree:0",
                    "--no-checkout",
                    repo_url.as_str(),
                    "trees",
                ],
                true,
                vec![
                    served(InfoRefs, None),
                    served(UploadPack, None),
                    served(UploadPack, Some("tree:0")),
                ],
            ),
            (
                // Past the tree depth the allowlist bounds.
                "refused tree depth",
                &member,
                vec![
                    "clone",
                    "--filter=tree:1",
                    "--no-checkout",
                    repo_url.as_str(),
                    "deep",
                ],
                false,
                vec![
                    served(InfoRefs, None),
                    served(UploadPack, None),
                    served(UploadPack, Some("tree:1")),
                ],
            ),
            (
                // Authorized and recorded; then Git refuses the filter.
                "refused filter",
                &member,
                vec![
                    "clone",
                    "--filter=blob:limit=1",
                    "--no-checkout",
                    repo_url.as_str(),
                    "limit",
                ],
                false,
                vec![
                    served(InfoRefs, None),
                    served(UploadPack, None),
                    served(UploadPack, Some("blob:limit=1")),
                ],
            ),
            (
                "stranger",
                &auth(&stranger),
                vec!["ls-remote", repo_url.as_str()],
                false,
                vec![refused(InfoRefs)],
            ),
        ] {
            let mut args_with_auth = vec!["-c", keys.as_str(), "-c", "protocol.version=2"];
            args_with_auth.extend(args);
            {
                let (seen_ok, steps) = {
                    let mut command = tokio::process::Command::new("git");
                    command.current_dir(scratch).args(&args_with_auth);
                    super::super::super::transport::harden_git_env(&mut command);
                    let ok = command.output().await.unwrap().status.success();
                    let snapshot = tracer.0.lock().unwrap().clone();
                    keep(&mut trace);
                    tracer.0.lock().unwrap().clear();
                    (ok, snapshot)
                };
                let steps: Vec<_> = steps
                    .into_iter()
                    .map(|step| match step.action {
                        ReadAction::Read {
                            door,
                            filter,
                            outcome,
                            record,
                            ..
                        } => (door, filter, outcome, record.is_some()),
                        other => panic!("{label}: {other:?}"),
                    })
                    .collect();
                assert_eq!((seen_ok, steps), (ok, expected), "{label}");
            }
        }

        // The deferred blob of the filtered clone, fetched on demand: one more
        // filtered fetch, served and recorded.
        let partial = scratch.join("partial");
        let lazy = [
            "-c",
            member.as_str(),
            "cat-file",
            "-p",
            "origin/main:main.txt",
        ];
        let mut command = tokio::process::Command::new("git");
        command.current_dir(&partial).args(lazy);
        super::super::super::transport::harden_git_env(&mut command);
        let output = command.output().await.unwrap();
        assert!(
            output.status.success(),
            "deferred fetch: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let lazy_steps = tracer.0.lock().unwrap().clone();
        keep(&mut trace);
        tracer.0.lock().unwrap().clear();
        assert!(
            lazy_steps.iter().any(|step| matches!(
                &step.action,
                ReadAction::Read {
                    door: UploadPack,
                    outcome: ReadOutcome::Served,
                    record: Some(_),
                    filter: Some(_),
                    ..
                }
            )),
            "deferred fetch: {lazy_steps:?}"
        );

        // Early refusals and the push advertisement, by request.
        let host = addr.to_string();
        for (label, service, keys, status, outcome) in [
            (
                "receive-pack discovery",
                "git-receive-pack",
                &f.member,
                StatusCode::OK,
                ReadOutcome::Served,
            ),
            (
                "receive-pack stranger",
                "git-receive-pack",
                &stranger,
                StatusCode::NOT_FOUND,
                ReadOutcome::Refused,
            ),
            (
                "unknown service",
                "git-upload-archive",
                &f.member,
                StatusCode::BAD_REQUEST,
                ReadOutcome::Refused,
            ),
        ] {
            let request = Request::builder()
                .uri(format!(
                    "/git/{owner}/{}/info/refs?service={service}",
                    f.repo
                ))
                .header("host", &host)
                .header("authorization", token(keys, "GET", &repo_url, None))
                .body(Body::empty())
                .unwrap();
            let response = super::super::super::transport::git_router(f.state.clone())
                .oneshot(request)
                .await
                .unwrap();
            let steps = tracer.0.lock().unwrap().clone();
            keep(&mut trace);
            tracer.0.lock().unwrap().clear();
            let shown: Vec<_> = steps
                .iter()
                .map(|step| match &step.action {
                    ReadAction::Read {
                        door,
                        filter,
                        outcome,
                        ..
                    } => (*door, filter.clone(), *outcome),
                    other => panic!("{label}: {other:?}"),
                })
                .collect();
            assert_eq!(
                (response.status(), shown),
                (status, vec![(InfoRefs, None, outcome)]),
                "{label}"
            );
        }
        server.abort();

        // What storage committed: the fetch door's rows for this repository.
        let rows: Vec<(i64, Vec<u8>, String)> = sqlx::query_as(
            "SELECT seq, actor_pubkey, detail->>'manifest' FROM audit_log \
             WHERE community_id=$1 AND action='git_read' AND object_id=$2 \
             AND detail->>'door'='fetch' ORDER BY seq",
        )
        .bind(f.tenant.community().as_uuid())
        .bind(&repo)
        .fetch_all(&f.pool)
        .await
        .unwrap();
        let receipts: Vec<_> = rows
            .into_iter()
            .map(|(seq, actor, manifest)| {
                ReadStep::new(ReadAction::Receipt {
                    community,
                    seq: u64::try_from(seq).unwrap(),
                    repo: OpaqueId(repo.clone()),
                    actor: ActorLabel(hex::encode(actor)),
                    manifest: OpaqueId(manifest),
                })
            })
            .collect();
        let required = ["governed", "read", "receipt"];
        let replay = [trace.clone(), receipts.clone()].concat();
        check_read_trace(&replay, &required).expect("the recorded trace checks");
        let served_count = trace
            .iter()
            .filter(|step| {
                matches!(
                    step.action,
                    ReadAction::Read {
                        outcome: ReadOutcome::Served,
                        record: Some(_),
                        ..
                    }
                )
            })
            .count();
        assert_eq!(receipts.len(), served_count, "one row per recorded read");
        for missing in 0..receipts.len() {
            let mut short = receipts.clone();
            short.remove(missing);
            check_read_trace(&[trace.clone(), short].concat(), &required)
                .expect_err("a read whose row is missing fails replay");
        }
    }

    /// A writer may post in a channel but not read it (#10207), and no Git
    /// grant lifts that: neither a writer agent's own grant nor one issued by
    /// an owner the channel made a writer earns a partial clone, or the
    /// deferred blob fetch of a clone made while it could read. Each refusal
    /// leaves only refused read steps and no `git_read` row. Between the arms
    /// the same agent, credited by the same grant, is served, so each refusal
    /// is the writer role's.
    /// Mutations, one per arm: drop `credit`'s writer early return → RED at
    /// the direct arm (the member owner's read grant credits the writer agent
    /// a guest); map a writer to `Member` in `git_role`, as a bot is → RED at
    /// the capped arm. Dropping `git_role`'s writer arm alone stays green: it
    /// credits `Writer`, which the door's guest minimum still refuses.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_granted_writer_gets_no_partial_clone_read() {
        use buzz_conformance::git_read::{ReadAction, ReadOutcome};
        let mut f = Fixture::new().await;
        let tracer = Arc::new(VecReadTracer::default());
        let mut state = (*f.state).clone();
        state.read_tracer = tracer.clone();
        f.state = Arc::new(state);
        f.floor().await;
        let community = f.tenant.community();
        // An agent outside the channel, owned by the maintainer (a member),
        // reading through the maintainer's read grant alone.
        let agent = Keys::generate();
        f.state
            .db
            .ensure_user(Scope::Home(community), agent.public_key().as_bytes())
            .await
            .unwrap();
        assert!(f
            .state
            .db
            .set_agent_owner(
                Scope::Home(community),
                agent.public_key().as_bytes(),
                f.maintainer.public_key().as_bytes()
            )
            .await
            .unwrap());
        f.grant(&f.maintainer, &agent, "read", 1800).await;
        let make_writer = |key: &Keys| {
            let (state, channel, key, by) = (
                Arc::clone(&f.state),
                f.channel,
                key.public_key(),
                f.owner.public_key(),
            );
            async move {
                state
                    .db
                    .add_member(
                        buzz_db::Scope::Channel(community, channel),
                        key.as_bytes(),
                        MemberRole::Writer,
                        Some(by.as_bytes()),
                    )
                    .await
                    .unwrap();
            }
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        sqlx::query("UPDATE communities SET host = $1 WHERE id = $2")
            .bind(addr.to_string())
            .bind(community.as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        let router = next_release_discovery(&f);
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let repo_url = format!(
            "http://{addr}/git/{}/{}",
            f.owner.public_key().to_hex(),
            f.repo
        );
        let auth = format!(
            "http.extraHeader=Authorization: {}",
            token(&agent, "GET", &repo_url, None)
        );
        // Run git as the agent in `dir`: whether it succeeded, and the
        // outcome of each read step it caused.
        let git_as_agent = |dir: std::path::PathBuf, args: Vec<String>| {
            let (auth, tracer) = (auth.clone(), tracer.clone());
            async move {
                let mut command = tokio::process::Command::new("git");
                command
                    .current_dir(dir)
                    .args(["-c", auth.as_str(), "-c", "protocol.version=2"])
                    .args(args);
                super::super::super::transport::harden_git_env(&mut command);
                let ok = command.output().await.unwrap().status.success();
                let outcomes: Vec<_> = tracer
                    .0
                    .lock()
                    .unwrap()
                    .drain(..)
                    .map(|step| match step.action {
                        ReadAction::Read { outcome, .. } => outcome,
                        other => panic!("{other:?}"),
                    })
                    .collect();
                (ok, outcomes)
            }
        };
        let scratch = f.scratch.path().to_path_buf();
        let clone = |name: &str| {
            let args = [
                "clone",
                "--filter=blob:none",
                "--no-checkout",
                repo_url.as_str(),
                name,
            ];
            git_as_agent(scratch.clone(), args.map(String::from).to_vec())
        };
        let deferred_blob = |name: &str| {
            let args = ["cat-file", "-p", "origin/main:main.txt"];
            git_as_agent(scratch.join(name), args.map(String::from).to_vec())
        };
        let served = |(ok, outcomes): (bool, Vec<ReadOutcome>), label: &str| {
            assert!(
                ok && !outcomes.is_empty() && outcomes.iter().all(|o| *o == ReadOutcome::Served),
                "{label}: {ok} {outcomes:?}"
            );
        };
        let refused = |(ok, outcomes): (bool, Vec<ReadOutcome>), label: &str| {
            assert!(
                !ok && !outcomes.is_empty() && outcomes.iter().all(|o| *o == ReadOutcome::Refused),
                "{label}: {ok} {outcomes:?}"
            );
        };

        served(clone("direct").await, "a grant-credited partial clone");
        served(clone("capped").await, "a second grant-credited clone");
        let rows = f.reads(&agent).await.len();
        assert!(rows > 0, "the granted reads are recorded");

        // Direct: the agent itself made a writer, its grant still live.
        make_writer(&agent).await;
        refused(clone("refused-direct").await, "a writer's partial clone");
        refused(
            deferred_blob("direct").await,
            "a writer's deferred blob fetch",
        );
        assert_eq!(f.reads(&agent).await.len(), rows, "no row for a writer");
        // Control: out of the channel again, the grant credits it again.
        f.state
            .db
            .remove_member(
                buzz_db::Scope::Channel(community, f.channel),
                agent.public_key().as_bytes(),
                f.owner.public_key().as_bytes(),
            )
            .await
            .unwrap();
        served(deferred_blob("direct").await, "the grant reads once more");
        let rows = f.reads(&agent).await.len();

        // Capped: an owner the channel made a writer caps its grant to nothing.
        make_writer(&f.maintainer).await;
        refused(
            clone("refused-capped").await,
            "a writer owner's agent's clone",
        );
        refused(
            deferred_blob("capped").await,
            "a writer owner's agent's blob fetch",
        );
        assert_eq!(f.reads(&agent).await.len(), rows, "no row when capped");
        server.abort();
    }

    /// Seeds state-for-community, and evidence-for-community as far as the
    /// relay has an evidence door: the doors that show a repository's state
    /// are the repository's, not the community's. A community member who
    /// owns another of its channels is refused at each and leaves no row;
    /// the repository's channel member is served at the same doors. The
    /// relay has no evidence read: evidence shows only through the land and
    /// its receipts, so the door that takes it stands in, and keeps nothing
    /// from the neighbor.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_place_elsewhere_in_the_community_reaches_no_repository_door() {
        use buzz_core::governance::{Evidence, EvidenceBody};
        let f = Fixture::new().await;
        f.floor().await;
        let community = f.tenant.community();
        let neighbor = Keys::generate();
        let elsewhere = uuid::Uuid::new_v4();
        f.state
            .db
            .ensure_user(Scope::Home(community), neighbor.public_key().as_bytes())
            .await
            .unwrap();
        f.state
            .db
            .create_channel_with_id(
                buzz_db::Scope::Channel(community, elsewhere),
                &format!("elsewhere-{elsewhere}"),
                buzz_db::channel::ChannelType::Stream,
                buzz_db::channel::ChannelVisibility::Open,
                None,
                neighbor.public_key().as_bytes(),
                None,
            )
            .await
            .unwrap();
        sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'member')")
            .bind(community.as_uuid())
            .bind(neighbor.public_key().to_hex())
            .execute(&f.pool)
            .await
            .unwrap();

        let owner = f.owner.public_key().to_hex();
        let repo = super::super::super::land::coordinate(&owner, &f.repo).to_string();
        let repo_url = format!("http://{}/git/{owner}/{}", f.tenant.host(), f.repo);
        for (door, refused) in [
            ("fetch", StatusCode::NOT_FOUND),
            ("default branch", StatusCode::NOT_FOUND),
            ("effective", StatusCode::FORBIDDEN),
            ("receipts", StatusCode::FORBIDDEN),
            ("rules", StatusCode::FORBIDDEN),
        ] {
            for (key, expected) in [(&f.member, StatusCode::OK), (&neighbor, refused)] {
                let status = match door {
                    "fetch" => {
                        let request = Request::builder()
                            .uri(format!(
                                "/git/{owner}/{}/info/refs?service=git-upload-pack",
                                f.repo
                            ))
                            .header("host", f.tenant.host())
                            .header("authorization", token(key, "GET", &repo_url, None))
                            .body(Body::empty())
                            .unwrap();
                        super::super::super::transport::git_router(f.state.clone())
                            .oneshot(request)
                            .await
                            .unwrap()
                            .status()
                    }
                    "default branch" => f.call(key, None, None).await.0,
                    "effective" => {
                        f.query(key, json!([{"git_effective": 1, "repo": repo}]))
                            .await
                    }
                    "receipts" => {
                        f.query(key, json!([{"git_receipts": 1, "repo": repo}]))
                            .await
                    }
                    _ => {
                        f.query(
                            key,
                            json!([{"governance_head": 1, "document": format!("rules:{repo}")}]),
                        )
                        .await
                    }
                };
                assert_eq!(status, expected, "{door}");
            }
        }

        for (key, takes) in [(&f.member, true), (&neighbor, false)] {
            let approval = Evidence {
                community: *community.as_uuid(),
                repo: repo.clone(),
                git_ref: "refs/heads/main".into(),
                head: "a".repeat(40),
                base: "b".repeat(40),
                body: EvidenceBody::Approval { approved: true },
            }
            .builder()
            .unwrap()
            .sign_with_keys(key)
            .unwrap();
            let auth = crate::handlers::ingest::IngestAuth::Http {
                pubkey: key.public_key(),
                scopes: vec![buzz_auth::Scope::ReposWrite],
                auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
                issuer: None,
            };
            let taken =
                crate::handlers::ingest::ingest_event(&f.state, &f.tenant, approval, auth).await;
            match taken {
                Ok(_) => assert!(takes, "the neighbor's evidence was taken"),
                Err(crate::handlers::ingest::IngestError::AuthFailed(reason)) if !takes => {
                    assert!(reason.contains("governance authority required"), "{reason}")
                }
                Err(e) => panic!("evidence: {e:?}"),
            }
            let kept: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM audit_log WHERE community_id=$1 \
                 AND action='git_evidence' AND actor_pubkey=$2",
            )
            .bind(community.as_uuid())
            .bind(key.public_key().to_bytes().to_vec())
            .fetch_one(&f.pool)
            .await
            .unwrap();
            assert_eq!(kept, i64::from(takes), "evidence kept");
        }

        assert_eq!(
            f.reads(&f.member).await,
            ["fetch", "state", "state", "state", "state"]
        );
        assert!(
            f.reads(&neighbor).await.is_empty(),
            "a refusal records nothing"
        );
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn ungoverned_fetches_do_not_wait_for_repository_row_lock() {
        use crate::api::git::reads::{decide, Decision, Door};
        use std::time::{Duration, Instant};

        let f = Fixture::new().await;
        let community = f.tenant.community();
        let repo = crate::api::git::land::coordinate(&f.owner.public_key().to_hex(), &f.repo);
        assert_eq!(
            f.state
                .db
                .git_repo_channel(community, &repo, Some(f.channel))
                .await
                .unwrap(),
            Some(f.channel)
        );
        let picked = f.snapshot().await.digest;
        let reader = f.member.public_key().to_bytes();
        let read = || {
            decide(
                &f.state,
                community,
                &repo,
                &reader,
                true,
                Door::Fetch,
                Some(&picked),
            )
        };
        assert_eq!(read().await.unwrap().0, Decision::Shown);

        // Compare eight clients against the same community. During the
        // concurrent land, a moved read picks the new committed digest.
        let sample = async || {
            let start = Instant::now();
            let read_current = async || {
                let mut digest = picked.clone();
                for _ in 0..3 {
                    match decide(
                        &f.state,
                        community,
                        &repo,
                        &reader,
                        true,
                        Door::Fetch,
                        Some(&digest),
                    )
                    .await
                    .unwrap()
                    .0
                    {
                        Decision::Shown => return,
                        Decision::Refused => panic!("reader lost access during the sample"),
                        Decision::Moved => {
                            digest = f
                                .state
                                .db
                                .git_repo_manifest(community, &repo)
                                .await
                                .unwrap()
                                .unwrap();
                        }
                    }
                }
                panic!("manifest changed more than once during the sample");
            };
            for _ in 0..8 {
                futures::future::join_all((0..8).map(|_| read_current())).await;
            }
            start.elapsed()
        };
        let ungoverned = sample().await;
        eprintln!(
            "{} 64 fetch decisions, one community, ungoverned: {ungoverned:?}",
            chrono::Utc::now()
        );

        let mut writer = f.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM git_repo_names WHERE community_id=$1 AND repo_id=$2 FOR UPDATE")
            .bind(community.as_uuid())
            .bind(&repo.name)
            .fetch_one(&mut *writer)
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), read()).await;
        writer.rollback().await.unwrap();
        assert!(f.reads(&f.member).await.is_empty());
        f.floor().await;
        let governed = sample().await;
        eprintln!(
            "{} 64 fetch decisions, one community, governed: {governed:?}",
            chrono::Utc::now()
        );
        assert_eq!(f.reads(&f.member).await.len(), 64);

        let (land_ready, release_land) = crate::nip_fi_test_hooks::git_swap_hook::arm(community);
        let load = async {
            tokio::time::timeout(Duration::from_secs(30), land_ready)
                .await
                .expect("land reached the swap")
                .unwrap();
            let readers = sample();
            tokio::pin!(readers);
            // Start the first wave while the land is inside its transaction.
            assert!(futures::poll!(readers.as_mut()).is_pending());
            release_land.notify_one();
            readers.await
        };
        let (overlap, ()) = tokio::join!(load, land_branch(&f, "read-load"));
        eprintln!(
            "{} 64 fetch decisions, one community, governed with a concurrent land: {overlap:?}",
            chrono::Utc::now()
        );
        assert_eq!(f.reads(&f.member).await.len(), 128);
        assert_eq!(
            result
                .expect("read waited for the repository row")
                .unwrap()
                .0,
            Decision::Shown
        );
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn search_hydration_checks_canonical_git_kind() {
        let f = Fixture::new().await;
        let community = f.tenant.community();
        let scope = Scope::Community(community);
        let repo = crate::api::git::land::coordinate(&f.owner.public_key().to_hex(), &f.repo);
        assert_eq!(
            f.state
                .db
                .git_repo_channel(community, &repo, Some(f.channel))
                .await
                .unwrap(),
            Some(f.channel)
        );
        sqlx::query("UPDATE channels SET visibility='private' WHERE community_id=$1 AND id=$2")
            .bind(community.as_uuid())
            .bind(f.channel)
            .execute(&f.pool)
            .await
            .unwrap();
        let announcement = f
            .state
            .db
            .query_events(
                scope.clone(),
                &buzz_db::EventQuery {
                    d_tag: Some(f.repo.clone()),
                    kinds: Some(vec![30617]),
                    ..buzz_db::EventQuery::for_community(community)
                },
            )
            .await
            .unwrap()
            .pop()
            .unwrap();
        let id = announcement.event.id.to_bytes();
        let timestamp = announcement.event.created_at.as_secs() as i64;
        let hits = [(id, timestamp)];
        let hint = buzz_search::SearchResult {
            hits: vec![buzz_search::SearchHit {
                event_id: id,
                kind: 9,
                pubkey: announcement.event.pubkey.to_bytes(),
                channel_id: announcement.channel_id,
                created_at: timestamp,
                rank: 1.0,
            }],
            page: 1,
        };
        assert!(!hint.includes_git_metadata());
        let reader = buzz_db::git_visibility::Reader {
            pubkey: f.member.public_key().to_bytes(),
            channel_ids: None,
        };
        let hydrate = || {
            f.state.search.hydrate_hits(
                &f.state.db,
                scope.clone(),
                "test_canonical_search_hydrate",
                &hits,
                Some(reader.clone()),
                &hint,
            )
        };
        let repo_is_hidden = |events: &[buzz_core::StoredEvent]| {
            events.iter().all(|event| event.event.id.to_bytes() != id)
        };
        assert!(!repo_is_hidden(&hydrate().await.unwrap()), "member control");

        f.state
            .db
            .remove_member(
                Scope::Channel(community, f.channel),
                f.member.public_key().as_bytes(),
                f.owner.public_key().as_bytes(),
            )
            .await
            .unwrap();
        // A hint-only routing decision leaves the canonical candidate for
        // authorization. Check that this control fails the same predicate.
        let candidates = f
            .state
            .db
            .get_events_by_ids_at_routed(scope.clone(), "test_canonical_search_hydrate", &hits)
            .await
            .unwrap();
        assert!(!repo_is_hidden(&candidates), "ordinary candidate control");
        assert!(repo_is_hidden(&hydrate().await.unwrap()));
        assert!(repo_is_hidden(
            &f.state
                .search
                .hydrate_hits(
                    &f.state.db,
                    scope,
                    "test_canonical_search_hydrate",
                    &hits,
                    None,
                    &hint,
                )
                .await
                .unwrap()
        ));
    }

    /// A read found ungoverned serves only what it picked before that
    /// decision. Each door is parked after it, while a floor goes up and a
    /// governed push lands a new commit on a new branch; resumed, it shows
    /// neither, and records nothing.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_read_found_ungoverned_serves_what_it_picked_before() {
        fn pkt(line: &str) -> String {
            format!("{:04x}{line}", line.len() + 4)
        }
        for door in [
            "advertisement",
            "tagged advertisement",
            "receive-pack advertisement",
            "upload-pack",
            "default branch",
        ] {
            let f = Fixture::new().await;
            let owner = f.owner.public_key().to_hex();
            let hydrate = |dir: &'static str| {
                let f = &f;
                let owner = owner.clone();
                async move {
                    let scratch = f.scratch.path().join(dir);
                    std::fs::create_dir(&scratch).unwrap();
                    super::super::super::hydrate::hydrate_for_write(
                        &f.state.git_store,
                        &f.tenant,
                        &owner,
                        &f.repo,
                        super::super::super::hydrate::HydrationOptions {
                            pack_cache: &f.state.git_pack_cache,
                            scratch_dir: &scratch,
                            max_pack_bytes: 1024 * 1024,
                            max_repo_bytes: 2 * 1024 * 1024,
                        },
                    )
                    .await
                    .unwrap()
                }
            };
            let _ = f.snapshot().await;
            if door == "tagged advertisement" {
                let (push, parent) = hydrate("tag").await;
                git(
                    push.path(),
                    &["update-ref", "refs/tags/v0", "refs/heads/main"],
                )
                .await;
                assert_eq!(
                    f.land_push(&push, &parent).await,
                    super::super::super::land::Verdict::Landed
                );
            }
            let before = f.snapshot().await.digest;
            let repo_url = format!("http://{}/git/{owner}/{}", f.tenant.host(), f.repo);
            let fetch_token = token(&f.member, "GET", &repo_url, None);
            let (method, path, body) = match door {
                "advertisement" | "tagged advertisement" => (
                    "GET",
                    "info/refs?service=git-upload-pack".to_string(),
                    String::new(),
                ),
                "receive-pack advertisement" => (
                    "GET",
                    "info/refs?service=git-receive-pack".to_string(),
                    String::new(),
                ),
                "upload-pack" => ("POST", "git-upload-pack".to_string(), String::new()),
                _ => ("GET", "default-branch".to_string(), String::new()),
            };
            // The governed commit, made now so upload-pack can want it.
            let (push, parent) = hydrate("governed").await;
            let commit = git(
                push.path(),
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "commit-tree",
                    "refs/heads/main^{tree}",
                    "-p",
                    "refs/heads/main",
                    "-m",
                    "governed",
                ],
            )
            .await;
            let commit = commit.trim().to_string();
            let main = git(push.path(), &["rev-parse", "refs/heads/main"]).await;
            let main = main.trim().to_string();
            let body = if door == "upload-pack" {
                format!("{}0000{}", pkt(&format!("want {commit}\n")), pkt("done\n"))
            } else {
                body
            };
            let request = Request::builder()
                .method(method)
                .uri(format!("/git/{owner}/{}/{path}", f.repo))
                .header("host", f.tenant.host())
                .header(
                    "authorization",
                    if door == "default branch" {
                        token(
                            &f.member,
                            "GET",
                            &format!("http://{}{}", f.tenant.host(), f.path()),
                            None,
                        )
                    } else {
                        fetch_token.clone()
                    },
                )
                .body(Body::from(body))
                .unwrap();
            let (arrived, release) =
                crate::nip_fi_test_hooks::git_read_decided_hook::arm(f.tenant.community());
            let router = super::super::super::transport::git_router(f.state.clone());
            let read = tokio::spawn(async move { router.oneshot(request).await.unwrap() });
            tokio::time::timeout(std::time::Duration::from_secs(30), arrived)
                .await
                .expect("the read decided ungoverned in time")
                .unwrap();
            f.floor().await;
            git(
                push.path(),
                &["update-ref", "refs/heads/governed-only", &commit],
            )
            .await;
            assert_eq!(
                f.land_push(&push, &parent).await,
                super::super::super::land::Verdict::Landed,
                "{door}"
            );
            assert_ne!(
                f.snapshot().await.digest,
                before,
                "{door}: the governed push landed"
            );
            release.notify_one();
            let response = read.await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            let shown = String::from_utf8_lossy(&bytes);
            if door.ends_with("advertisement") {
                assert_eq!(status, StatusCode::OK, "{door}: {shown}");
                assert!(
                    shown.contains(&format!("{main} refs/heads/main")),
                    "{door} shows what it picked: {shown}"
                );
            }
            assert!(
                !shown.contains("governed-only"),
                "{door} showed the governed ref: {shown}"
            );
            if door == "upload-pack" {
                assert!(
                    shown.contains(&format!("not our ref {commit}")),
                    "{door} refuses what it did not pick: {shown}"
                );
            } else {
                assert!(
                    !shown.contains(&commit),
                    "{door} showed the governed commit: {shown}"
                );
            }
            assert!(
                !bytes.windows(4).any(|w| w == b"PACK"),
                "{door} served the governed commit"
            );
            if door == "default branch" {
                assert!(
                    shown.contains(&before),
                    "{door} shows what it picked: {shown}"
                );
            }
            assert!(
                f.reads(&f.member).await.is_empty(),
                "{door}: no row for an ungoverned read"
            );
        }
    }

    /// A governed read is decided in one step after its door picks what it
    /// shows. Removed from the channel after the pick and before that step,
    /// the reader is refused and nothing is recorded; removed after it, the
    /// read shows what it picked, recorded with that manifest. A land after
    /// the pick and before that step sends the door back to pick again: it
    /// shows and records the landed manifest. A read whose record cannot be
    /// written shows nothing.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_read_is_decided_once_under_current_authority() {
        for door in ["advertisement", "upload-pack", "default branch"] {
            for case in ["revoked before", "revoked after", "moved", "unrecorded"] {
                let mut f = Fixture::new().await;
                let tracer = Arc::new(VecLandTracer::default());
                let mut state = (*f.state).clone();
                state.land_tracer = tracer.clone();
                f.state = Arc::new(state);
                f.floor().await;
                let community = f.tenant.community();
                let picked = f.snapshot().await;
                let main = picked.manifest.refs["refs/heads/main"].clone();
                let owner = f.owner.public_key().to_hex();
                let repo_url = format!("http://{}/git/{owner}/{}", f.tenant.host(), f.repo);
                let (method, path, body, url) = match door {
                    "advertisement" => (
                        "GET",
                        "info/refs?service=git-upload-pack",
                        String::new(),
                        repo_url.clone(),
                    ),
                    "upload-pack" => {
                        let want = format!("want {main}\n");
                        let body = format!("{:04x}{want}00000009done\n", want.len() + 4);
                        ("POST", "git-upload-pack", body, repo_url.clone())
                    }
                    _ => (
                        "GET",
                        "default-branch",
                        String::new(),
                        format!("http://{}{}", f.tenant.host(), f.path()),
                    ),
                };
                let request = Request::builder()
                    .method(method)
                    .uri(format!("/git/{owner}/{}/{path}", f.repo))
                    .header("host", f.tenant.host())
                    .header("authorization", token(&f.member, "GET", &url, None))
                    .body(Body::from(body))
                    .unwrap();
                let remove = || async {
                    f.state
                        .db
                        .remove_member(
                            buzz_db::Scope::Channel(community, f.channel),
                            f.member.public_key().as_bytes(),
                            f.owner.public_key().as_bytes(),
                        )
                        .await
                        .unwrap()
                };
                // A failing audit append for this community's reads only;
                // the name keeps concurrent fixtures apart.
                let fail = format!("git_read_fail_{}", community.as_uuid().simple());
                if case == "unrecorded" {
                    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                        "CREATE FUNCTION {fail}() RETURNS trigger LANGUAGE plpgsql AS \
                         $$BEGIN RAISE EXCEPTION 'audit unavailable'; END$$; \
                         CREATE TRIGGER {fail} BEFORE INSERT ON audit_log FOR EACH ROW \
                         WHEN (NEW.action = 'git_read' AND NEW.community_id = '{}') \
                         EXECUTE FUNCTION {fail}()",
                        community.as_uuid()
                    )))
                    .execute(&f.pool)
                    .await
                    .unwrap();
                }
                let hook = match case {
                    "revoked before" | "moved" => Some(
                        crate::nip_fi_test_hooks::git_read_picked_hook::arm(community),
                    ),
                    "revoked after" => Some(crate::nip_fi_test_hooks::git_read_decided_hook::arm(
                        community,
                    )),
                    _ => None,
                };
                let router = super::super::super::transport::git_router(f.state.clone());
                tracer.take();
                let read = tokio::spawn(async move { router.oneshot(request).await.unwrap() });
                if let Some((arrived, release)) = hook {
                    tokio::time::timeout(std::time::Duration::from_secs(30), arrived)
                        .await
                        .expect("the read reached its decision in time")
                        .unwrap();
                    if case == "moved" {
                        land_branch(&f, "moved").await;
                    } else {
                        remove().await;
                    }
                    release.notify_one();
                }
                let response = read.await.unwrap();
                let steps = tracer.take();
                let landed = f.snapshot().await.digest;
                if case == "unrecorded" {
                    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                        "DROP TRIGGER {fail} ON audit_log; DROP FUNCTION {fail}()"
                    )))
                    .execute(&f.pool)
                    .await
                    .unwrap();
                }
                let status = response.status();
                let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
                    .await
                    .unwrap();
                let shown = String::from_utf8_lossy(&bytes);
                let label = format!("{door}, {case}: {status} {shown}");
                let served = shown.contains(&main)
                    || shown.contains(&picked.digest)
                    || bytes.windows(4).any(|w| w == b"PACK");
                let rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
                    "SELECT detail->>'door', detail->>'manifest' FROM audit_log \
                     WHERE community_id=$1 AND action='git_read' AND actor_pubkey=$2 ORDER BY seq",
                )
                .bind(community.as_uuid())
                .bind(f.member.public_key().to_bytes().to_vec())
                .fetch_all(&f.pool)
                .await
                .unwrap();
                match case {
                    "revoked before" => {
                        buzz_conformance::git_land::check_land_trace(&steps, &["read"])
                            .expect("the final door's refused read replays");
                        let expected_version: i64 = sqlx::query_scalar(
                            "SELECT authority_version FROM git_repo_names WHERE community_id=$1 AND repo_id=$2 AND owner_pubkey=$3",
                        )
                        .bind(community.as_uuid())
                        .bind(&f.repo)
                        .bind(&owner)
                        .fetch_one(&f.pool)
                        .await
                        .unwrap();
                        assert!(
                            matches!(
                                steps.as_slice(),
                                [buzz_conformance::git_land::LandStep {
                                    action: buzz_conformance::git_land::LandAction::Read {
                                        authority: buzz_conformance::git_land::Authority::Read {
                                            own_role: buzz_conformance::git_land::ChannelRole::Ranked(
                                                buzz_conformance::git_land::Role::None,
                                            ),
                                            owner_role: None,
                                            ..
                                        },
                                        outcome: buzz_conformance::git_land::ReadOutcome::Refused,
                                        read_version: Some(read_version),
                                        ..
                                    }, ..
                                }] if *read_version == u64::try_from(expected_version).unwrap()
                            ),
                            "{label}: {steps:?}"
                        );
                        assert_eq!(status, StatusCode::NOT_FOUND, "{label}");
                        assert!(!served, "{label}");
                        assert!(rows.is_empty(), "{label}: refused, unrecorded");
                    }
                    "revoked after" => {
                        assert_eq!(status, StatusCode::OK, "{label}");
                        assert!(served, "{label}");
                        let door = if door == "default branch" {
                            "state"
                        } else {
                            "fetch"
                        };
                        assert_eq!(
                            rows,
                            [(Some(door.into()), Some(picked.digest.clone()))],
                            "{label}: recorded with the manifest it showed"
                        );
                        assert_eq!(
                            f.call(&f.member, None, None).await.0,
                            StatusCode::NOT_FOUND,
                            "{label}: the next read is refused"
                        );
                    }
                    "moved" => {
                        assert_eq!(status, StatusCode::OK, "{label}");
                        assert_ne!(landed, picked.digest, "{label}: the land moved it");
                        let door_name = if door == "default branch" {
                            "state"
                        } else {
                            "fetch"
                        };
                        assert_eq!(
                            rows,
                            [(Some(door_name.into()), Some(landed.clone()))],
                            "{label}: recorded with the manifest current at the decision"
                        );
                        match door {
                            "advertisement" => assert!(
                                shown.contains("refs/heads/moved"),
                                "{label}: shows the landed refs"
                            ),
                            "upload-pack" => assert!(served, "{label}"),
                            _ => assert!(shown.contains(&landed), "{label}: shows it"),
                        }
                    }
                    _ => {
                        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{label}");
                        assert!(!served, "{label}");
                        assert!(rows.is_empty(), "{label}");
                    }
                }
            }
        }
    }

    /// A Git read holds the manifest it decided on until it is recorded: a
    /// land waits for it, and the read's record comes before the land's.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_land_waits_for_a_read_that_decided_on_its_manifest() {
        for door in ["advertisement", "upload-pack"] {
            let f = Fixture::new().await;
            f.floor().await;
            let community = f.tenant.community();
            let picked = f.snapshot().await;
            let main = picked.manifest.refs["refs/heads/main"].clone();
            let owner = f.owner.public_key().to_hex();
            let url = format!("http://{}/git/{owner}/{}", f.tenant.host(), f.repo);
            let (method, path, body) = if door == "advertisement" {
                ("GET", "info/refs?service=git-upload-pack", String::new())
            } else {
                let want = format!("want {main}\n");
                let body = format!("{:04x}{want}00000009done\n", want.len() + 4);
                ("POST", "git-upload-pack", body)
            };
            let request = Request::builder()
                .method(method)
                .uri(format!("/git/{owner}/{}/{path}", f.repo))
                .header("host", f.tenant.host())
                .header("authorization", token(&f.member, "GET", &url, None))
                .body(Body::from(body))
                .unwrap();
            let (arrived, release) = crate::nip_fi_test_hooks::git_read_held_hook::arm(community);
            let router = super::super::super::transport::git_router(f.state.clone());
            let read = tokio::spawn(async move { router.oneshot(request).await.unwrap() });
            tokio::time::timeout(std::time::Duration::from_secs(30), arrived)
                .await
                .expect("the read reached its decision in time")
                .unwrap();
            // Only this fixture's connections can belong to its parked read.
            let readers: Vec<i32> = sqlx::query_scalar(
                "SELECT DISTINCT l.pid FROM pg_locks l JOIN pg_stat_activity a USING (pid) \
                 WHERE l.locktype = 'relation' AND l.relation = 'git_repo_names'::regclass \
                   AND l.mode = 'RowShareLock' AND l.granted \
                   AND a.state = 'idle in transaction' AND a.datname = current_database() \
                   AND a.application_name = current_setting('application_name')",
            )
            .fetch_all(&f.pool)
            .await
            .unwrap();
            let [reader] = readers[..] else {
                panic!("{door}: expected exactly one parked read, found {readers:?}")
            };
            let land = land_branch(&f, "after-read");
            tokio::pin!(land);
            // A backend waits on a lock the parked read holds.
            let blocked = async {
                loop {
                    let n: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM pg_locks \
                         WHERE NOT granted AND $1 = ANY(pg_blocking_pids(pid))",
                    )
                    .bind(reader)
                    .fetch_one(&f.pool)
                    .await
                    .unwrap();
                    if n > 0 {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            };
            tokio::select! {
                () = &mut land => panic!("{door}: the land passed the held read"),
                r = tokio::time::timeout(std::time::Duration::from_secs(30), blocked) => {
                    r.expect("the land waits on the read's share of the row")
                }
            }
            release.notify_one();
            let response = read.await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{door}");
            tokio::time::timeout(std::time::Duration::from_secs(30), land)
                .await
                .expect("the land finishes once the read commits");
            let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT action, detail->>'manifest' FROM audit_log \
                 WHERE community_id=$1 AND action IN ('git_read','git_landed') ORDER BY seq",
            )
            .bind(community.as_uuid())
            .fetch_all(&f.pool)
            .await
            .unwrap();
            let read_at = rows
                .iter()
                .position(|(a, _)| a == "git_read")
                .expect("read");
            assert_eq!(
                rows[read_at].1.as_deref(),
                Some(picked.digest.as_str()),
                "{door}"
            );
            assert!(
                rows[read_at + 1..].iter().any(|(a, _)| a == "git_landed"),
                "{door}: the land is recorded after the read: {rows:?}"
            );
        }
    }

    /// Land a new branch at `main`, as the owner.
    async fn land_branch(f: &Fixture, branch: &str) {
        let scratch = f.scratch.path().join(branch);
        std::fs::create_dir(&scratch).unwrap();
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &f.owner.public_key().to_hex(),
            &f.repo,
            super::super::super::hydrate::HydrationOptions {
                pack_cache: &f.state.git_pack_cache,
                scratch_dir: &scratch,
                max_pack_bytes: 1024 * 1024,
                max_repo_bytes: 2 * 1024 * 1024,
            },
        )
        .await
        .unwrap();
        git(
            push.path(),
            &[
                "update-ref",
                &format!("refs/heads/{branch}"),
                "refs/heads/main",
            ],
        )
        .await;
        assert_eq!(
            f.land_push(&push, &parent).await,
            super::super::super::land::Verdict::Landed,
            "{branch} landed"
        );
    }

    /// A state read selects what it shows under its decision's locks: a
    /// rules change waits for the read, which shows the rules in force when
    /// it was decided and records the read before the change.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_state_read_shows_what_it_was_decided_on() {
        let f = Fixture::new().await;
        f.floor().await;
        let community = f.tenant.community();
        let owner = f.owner.public_key().to_hex();
        let repo = super::super::super::land::coordinate(&owner, &f.repo).to_string();
        let document = format!("rules:{repo}");
        let rules = |count: u32| {
            format!(
                r#"{{"version":1,"body":{{"type":"rules","rules":[{{"id":"review","refs":["refs/heads/main"],"labels":{{}},"require":[{{"type":"review","count":{count},"group":null}}]}}]}}}}"#
            )
        };
        let first = f
            .govern(
                &f.owner,
                &document,
                &buzz_core::governance::ExpectedHead::Absent,
                &rules(1),
            )
            .await;
        let body = json!([{"governance_head": 1, "document": document}]).to_string();
        let url =
            crate::api::bridge::nip98_expected_url(&f.state.config.relay_url, &f.tenant, "/query");
        let request = Request::builder()
            .method("POST")
            .uri("/query")
            .header("host", f.tenant.host())
            .header("authorization", token(&f.member, "POST", &url, Some(&body)))
            .body(Body::from(body))
            .unwrap();
        let (arrived, release) = crate::nip_fi_test_hooks::git_read_picked_hook::arm(community);
        let router = crate::router::build_router(f.state.clone());
        let read = tokio::spawn(async move { router.oneshot(request).await.unwrap() });
        tokio::time::timeout(std::time::Duration::from_secs(30), arrived)
            .await
            .expect("the read selected its state in time")
            .unwrap();
        let (expected, second) = (
            buzz_core::governance::ExpectedHead::Event(first.to_hex()),
            rules(2),
        );
        let change = f.govern(&f.owner, &document, &expected, &second);
        tokio::pin!(change);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), &mut change)
                .await
                .is_err(),
            "the rules change waits for the read"
        );
        release.notify_one();
        let (status, shown) = response(read.await.unwrap()).await;
        let second = change.await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        assert_eq!(
            shown["head"]["id"],
            first.to_hex(),
            "shows the rules it was decided on"
        );
        let (read_seq, changed_seq): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT seq FROM audit_log WHERE community_id=$1 AND action='git_read' \
             AND actor_pubkey=$2 ORDER BY seq DESC LIMIT 1), \
             (SELECT seq FROM audit_log WHERE community_id=$1 AND action='governance_changed' \
             AND detail->'state'->>'id'=$3)",
        )
        .bind(community.as_uuid())
        .bind(f.member.public_key().to_bytes().to_vec())
        .bind(second.to_hex())
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert!(
            read_seq < changed_seq,
            "the read is recorded before the change"
        );
    }

    /// Membership works independently; without membership the owner grant
    /// must cover the repository, action and current floor lifetime.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn an_agent_pushes_by_membership_or_a_live_grant() {
        use super::super::super::land::Verdict;
        let f = Fixture::new().await;
        let agent = Keys::generate();
        f.add(&agent).await;
        f.state
            .db
            .add_member(
                buzz_db::Scope::Channel(f.tenant.community(), f.channel),
                agent.public_key().as_bytes(),
                MemberRole::Member,
                Some(f.owner.public_key().as_bytes()),
            )
            .await
            .unwrap();
        assert!(f
            .state
            .db
            .set_agent_owner(
                Scope::Home(f.tenant.community()),
                agent.public_key().as_bytes(),
                f.owner.public_key().as_bytes()
            )
            .await
            .unwrap());
        let floor = f.floor().await;
        // Reconcile the legacy fixture manifest before a governed land.
        let _ = f.snapshot().await;
        let push = |branch: &'static str| {
            let f = &f;
            let agent = agent.clone();
            async move {
                let (push, parent) = super::super::super::hydrate::hydrate_for_write(
                    &f.state.git_store,
                    &f.tenant,
                    &f.owner.public_key().to_hex(),
                    &f.repo,
                    super::super::super::hydrate::HydrationOptions {
                        pack_cache: &f.state.git_pack_cache,
                        scratch_dir: f.scratch.path(),
                        max_pack_bytes: 1024 * 1024,
                        max_repo_bytes: 2 * 1024 * 1024,
                    },
                )
                .await
                .unwrap();
                git(push.path(), &["update-ref", branch, "refs/heads/main"]).await;
                f.land_push_as(&agent, &push, &parent).await
            }
        };
        let refused = |v: &Verdict| matches!(v, Verdict::Refused(_));
        let repo = super::super::super::land::coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let elsewhere =
            super::super::super::land::coordinate(&f.owner.public_key().to_hex(), "other");
        // Replace the agent's grants with exactly one, recorded 20s ago.
        let only = |issuer: &Keys,
                    scope: Option<&buzz_core::governance::RepoCoordinate>,
                    level: &'static str,
                    expires_in: Option<i64>| {
            let (pool, community) = (f.pool.clone(), f.tenant.community());
            let (issuer, agent) = (issuer.public_key(), agent.public_key());
            let scope = scope.cloned();
            async move {
                sqlx::query("DELETE FROM git_grants WHERE community_id = $1")
                    .bind(community.as_uuid())
                    .execute(&pool)
                    .await
                    .unwrap();
                super::super::super::authority::test_grants::give(
                    &pool,
                    community,
                    issuer.as_bytes(),
                    agent.as_bytes(),
                    scope.as_ref(),
                    level,
                    expires_in,
                )
                .await
            }
        };

        assert_eq!(push("refs/heads/member").await, Verdict::Landed);
        only(&f.owner, Some(&repo), "push", Some(-1)).await;
        assert_eq!(
            push("refs/heads/member-expired").await,
            Verdict::Landed,
            "a lapsed grant leaves direct membership"
        );
        f.state
            .db
            .remove_member(
                buzz_db::Scope::Channel(f.tenant.community(), f.channel),
                agent.public_key().as_bytes(),
                f.owner.public_key().as_bytes(),
            )
            .await
            .unwrap();
        let v = push("refs/heads/a").await;
        assert!(refused(&v), "lapsed grant, no membership: {v:?}");
        for (issuer, scope, level, expires_in, why) in [
            (
                &f.owner,
                Some(&repo),
                "read",
                Some(1800),
                "a read grant does not push",
            ),
            (
                &f.member,
                Some(&repo),
                "push",
                Some(1800),
                "only the recorded owner's grant counts",
            ),
            (
                &f.owner,
                Some(&elsewhere),
                "push",
                Some(1800),
                "another repository's grant",
            ),
            // The floor caps the lifetime from when the relay recorded it.
            (&f.owner, Some(&repo), "push", None, "unbounded under a cap"),
            (
                &f.owner,
                Some(&repo),
                "push",
                Some(3581),
                "one second over the cap",
            ),
        ] {
            only(issuer, scope, level, expires_in).await;
            let v = push("refs/heads/b").await;
            assert!(refused(&v), "{why}: {v:?}");
        }
        only(&f.owner, Some(&repo), "push", Some(3580)).await;
        assert_eq!(
            push("refs/heads/b").await,
            Verdict::Landed,
            "exactly the cap"
        );
        only(&f.owner, Some(&repo), "manage", Some(60)).await;
        assert_eq!(
            push("refs/heads/d").await,
            Verdict::Landed,
            "manage includes push"
        );
        only(&f.owner, None, "push", Some(1800)).await;
        assert_eq!(
            push("refs/heads/e").await,
            Verdict::Landed,
            "every repository"
        );
        // Tightening the floor's cap ends a grant recorded under the old one.
        f.govern(
            &f.owner,
            "floor",
            &buzz_core::governance::ExpectedHead::Event(floor.to_hex()),
            r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{},"max_grant_seconds":600}}"#,
        )
        .await;
        let v = push("refs/heads/f").await;
        assert!(refused(&v), "a 1820s grant under a 600s cap: {v:?}");
        only(&f.owner, None, "push", Some(500)).await;
        assert_eq!(
            push("refs/heads/f").await,
            Verdict::Landed,
            "within the new cap"
        );

        // Revoking a grant before the land commits refuses it; the land
        // that committed first stands.
        let grant = only(&f.owner, Some(&repo), "push", Some(500)).await;
        super::super::super::authority::test_grants::revoke(&f.pool, f.tenant.community(), &grant)
            .await;
        let v = push("refs/heads/g").await;
        assert!(refused(&v), "revoked: {v:?}");

        // A grant live at decision time must still be live at the swap.
        let before = f
            .state
            .db
            .git_repo_manifest(f.tenant.community(), &repo)
            .await
            .unwrap();
        // Manage and push grants that outlive the run: each route's deadline
        // is its grant's stored expiry. A change that needs admin has its
        // deadline lapsed at the swap by the test hook, so it is superseded;
        // one that needs only push is credited to the push grant and lands.
        sqlx::query("DELETE FROM git_grants WHERE community_id = $1")
            .bind(f.tenant.community().as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        let (issuer, grantee) = (f.owner.public_key(), agent.public_key());
        let give = |level: &'static str, expires_in: i64| {
            super::super::super::authority::test_grants::give(
                &f.pool,
                f.tenant.community(),
                issuer.as_bytes(),
                grantee.as_bytes(),
                Some(&repo),
                level,
                Some(expires_in),
            )
        };
        // Neither can lapse during the run: the swap hook lapses the manage
        // grant after the decision instead.
        let until = |id: String| {
            let (pool, community) = (f.pool.clone(), f.tenant.community());
            async move {
                sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
                    "SELECT expires_at FROM git_grants \
                     WHERE community_id = $1 AND grant_event_id = $2",
                )
                .bind(community.as_uuid())
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        let manage_until = until(give("manage", 400).await).await;
        let push_until = until(give("push", 500).await).await;
        for (needs, verdict, credited) in [
            (MemberRole::Admin, Verdict::Superseded, None),
            (MemberRole::Member, Verdict::Landed, Some("member")),
        ] {
            let serving = buzz_deletion::acquire_serving_write(
                &f.state.db,
                f.tenant.community(),
                "expiry-review",
            )
            .await
            .unwrap();
            // The manage grant lapses between the decision and the swap.
            let landed = super::super::super::land::swap_hooks::LAPSED
                .scope(
                    manage_until,
                    super::super::super::land::land(
                        &f.state,
                        serving.lease(),
                        super::super::super::land::Change {
                            kind: "push",
                            repo: &repo,
                            actor: agent.public_key().as_bytes(),
                            seen: before.as_deref(),
                            new: before.as_deref().unwrap(),
                            updates: &[],
                            brought: Some(&[]),
                            issuer_until: None,
                            virtual_grant: None,
                            notice: None,
                        },
                        async |_tx, authority| {
                            let permitted = authority.role.is_some_and(|r| r.has_at_least(needs));
                            // Each route carries the latest expiry among the grants
                            // that reach it: the manage grant's for admin, the push
                            // grant's for member and guest, and none for the agent's
                            // own (absent) role.
                            let until = authority.valid_until;
                            match authority.role {
                                Some(MemberRole::Admin) => {
                                    assert_eq!(until, Some(manage_until), "admin")
                                }
                                Some(MemberRole::Member | MemberRole::Guest) => {
                                    assert_eq!(until, Some(push_until), "member")
                                }
                                role => assert_eq!(until, None, "{role:?}"),
                            }
                            Ok(super::super::super::gate::Decision {
                                verdict: if permitted {
                                    Ok(())
                                } else {
                                    Err(vec![buzz_core::git_perms::Denial {
                                        ref_name: "HEAD".into(),
                                        reason: "role required".into(),
                                    }])
                                },
                                counted: Default::default(),
                                heads: None,
                            })
                        },
                    ),
                )
                .await
                .unwrap();
            assert_eq!(landed, verdict, "needs {needs:?}");
            if let Some(credited) = credited {
                let role: Option<String> = sqlx::query_scalar(
                    "SELECT detail->>'role' FROM audit_log WHERE community_id = $1 \
                     AND action = 'git_landed' AND object_id = $2 ORDER BY seq DESC LIMIT 1",
                )
                .bind(f.tenant.community().as_uuid())
                .bind(repo.to_string())
                .fetch_one(&f.pool)
                .await
                .unwrap();
                assert_eq!(role.as_deref(), Some(credited), "the covering grant's role");
            }
            serving.finish().await.unwrap();
        }
        assert_eq!(
            f.state
                .db
                .git_repo_manifest(f.tenant.community(), &repo)
                .await
                .unwrap(),
            before
        );

        // A manage grant raises member authority, but this push only needs
        // member. Let the grant expire after deciding: the direct route wins.
        f.state
            .db
            .add_member(
                buzz_db::Scope::Channel(f.tenant.community(), f.channel),
                agent.public_key().as_bytes(),
                MemberRole::Member,
                Some(f.owner.public_key().as_bytes()),
            )
            .await
            .unwrap();
        let serving = buzz_deletion::acquire_serving_write(
            &f.state.db,
            f.tenant.community(),
            "member-expiry",
        )
        .await
        .unwrap();
        only(&f.owner, Some(&repo), "manage", Some(2)).await;
        let verdict = super::super::super::land::land(
            &f.state,
            serving.lease(),
            super::super::super::land::Change {
                kind: "push",
                repo: &repo,
                actor: agent.public_key().as_bytes(),
                seen: before.as_deref(),
                new: before.as_deref().unwrap(),
                updates: &[],
                brought: Some(&[]),
                issuer_until: None,
                virtual_grant: None,
                notice: None,
            },
            async |_tx, authority| {
                assert_eq!(authority.role, Some(MemberRole::Member));
                assert_eq!(authority.valid_until, None, "membership has no deadline");
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                Ok(super::super::super::gate::Decision {
                    verdict: Ok(()),
                    counted: Default::default(),
                    heads: None,
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(
            verdict,
            Verdict::Landed,
            "independent membership survives grant expiry"
        );
        // The receipt names the role that landed it, not the unused grant's.
        let role: Option<String> = sqlx::query_scalar(
            "SELECT detail->>'role' FROM audit_log WHERE community_id = $1 \
             AND action = 'git_landed' AND object_id = $2 ORDER BY seq DESC LIMIT 1",
        )
        .bind(f.tenant.community().as_uuid())
        .bind(repo.to_string())
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            role.as_deref(),
            Some("member"),
            "direct member, manage grant"
        );
        serving.finish().await.unwrap();
    }

    /// A land that needs a wildcard grant waits behind that grant's held
    /// revocation, then decides on the committed revocation: it is refused,
    /// the head stays put, and nothing records it as landed.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_land_waiting_on_a_wildcard_revocation_is_refused() {
        use super::super::super::land::Verdict;
        let f = Fixture::new().await;
        let agent = Keys::generate();
        f.add(&agent).await;
        assert!(f
            .state
            .db
            .set_agent_owner(
                Scope::Home(f.tenant.community()),
                agent.public_key().as_bytes(),
                f.owner.public_key().as_bytes()
            )
            .await
            .unwrap());
        f.state
            .db
            .remove_member(
                buzz_db::Scope::Channel(f.tenant.community(), f.channel),
                agent.public_key().as_bytes(),
                f.owner.public_key().as_bytes(),
            )
            .await
            .unwrap();
        f.floor().await;
        let _ = f.snapshot().await;
        let repo = super::super::super::land::coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let hydrate = || async {
            super::super::super::hydrate::hydrate_for_write(
                &f.state.git_store,
                &f.tenant,
                &f.owner.public_key().to_hex(),
                &f.repo,
                super::super::super::hydrate::HydrationOptions {
                    pack_cache: &f.state.git_pack_cache,
                    scratch_dir: f.scratch.path(),
                    max_pack_bytes: 1024 * 1024,
                    max_repo_bytes: 2 * 1024 * 1024,
                },
            )
            .await
            .unwrap()
        };
        let landed = || async {
            let n: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM audit_log WHERE community_id = $1 \
                 AND action = 'git_landed' AND object_id = $2",
            )
            .bind(f.tenant.community().as_uuid())
            .bind(repo.to_string())
            .fetch_one(&f.pool)
            .await
            .unwrap();
            n
        };
        let grant = super::super::super::authority::test_grants::give(
            &f.pool,
            f.tenant.community(),
            f.owner.public_key().as_bytes(),
            agent.public_key().as_bytes(),
            None,
            "push",
            Some(600),
        )
        .await;
        let (push, parent) = hydrate().await;
        git(
            push.path(),
            &["update-ref", "refs/heads/granted", "refs/heads/main"],
        )
        .await;
        assert_eq!(
            f.land_push_as(&agent, &push, &parent).await,
            Verdict::Landed,
            "the wildcard grant alone permits the push"
        );

        let (push, parent) = hydrate().await;
        git(
            push.path(),
            &["update-ref", "refs/heads/revoked", "refs/heads/main"],
        )
        .await;
        let (before, receipts) = (
            f.state
                .db
                .git_repo_manifest(f.tenant.community(), &repo)
                .await
                .unwrap(),
            landed().await,
        );
        let mut revoking = f
            .state
            .db
            .begin_event_write_transaction(buzz_db::WriteScope::Community(f.tenant.community()))
            .await
            .unwrap();
        let revoke = buzz_core::governance::revoke_command_builder(
            *f.tenant.community().as_uuid(),
            &buzz_core::governance::GrantScope::Community,
            &grant,
        )
        .unwrap()
        .sign_with_keys(&f.owner)
        .unwrap();
        let outcome = buzz_db::git_grants::prepare_command(
            &mut revoking,
            &revoke,
            !f.state.config.require_relay_membership,
        )
        .await
        .unwrap();
        assert!(
            matches!(
                outcome,
                buzz_db::git_grants::GrantOutcome::Revoked { replay: false, .. }
            ),
            "{outcome:?}"
        );
        let revoker = revoking.backend_pid().await.unwrap();
        let land = f.land_push_as(&agent, &push, &parent);
        tokio::pin!(land);
        // The shared synchronization point: a backend is blocked on an
        // advisory lock that this revocation holds.
        let blocked = async {
            loop {
                let n: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() \
                     AND wait_event_type = 'Lock' AND wait_event = 'advisory' \
                     AND $1 = ANY(pg_blocking_pids(pid))",
                )
                .bind(revoker)
                .fetch_one(&f.pool)
                .await
                .unwrap();
                if n > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        };
        tokio::select! {
            v = &mut land => panic!("the land passed the held revocation: {v:?}"),
            r = tokio::time::timeout(std::time::Duration::from_secs(30), blocked) => {
                r.expect("the land waits on the revocation's fence")
            }
        }
        revoking.commit().await.unwrap();
        let v = tokio::time::timeout(std::time::Duration::from_secs(30), land)
            .await
            .expect("the land decides once the revocation commits");
        assert!(
            matches!(v, Verdict::Refused(_)),
            "revoked while waiting: {v:?}"
        );
        assert_eq!(
            f.state
                .db
                .git_repo_manifest(f.tenant.community(), &repo)
                .await
                .unwrap(),
            before,
            "the head stays put"
        );
        assert_eq!(landed().await, receipts, "no receipt for the refused push");
    }

    /// With no floor to bound it, a manage grant can be unbounded. A direct
    /// member's change that membership permits is still credited to
    /// membership; only a change that needs the grant is credited to it.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn an_unbounded_grant_is_credited_only_where_it_is_needed() {
        use super::super::super::land::Verdict;
        let f = Fixture::new().await;
        let agent = Keys::generate();
        f.add(&agent).await;
        f.state
            .db
            .add_member(
                buzz_db::Scope::Channel(f.tenant.community(), f.channel),
                agent.public_key().as_bytes(),
                MemberRole::Member,
                Some(f.owner.public_key().as_bytes()),
            )
            .await
            .unwrap();
        assert!(f
            .state
            .db
            .set_agent_owner(
                Scope::Home(f.tenant.community()),
                agent.public_key().as_bytes(),
                f.owner.public_key().as_bytes()
            )
            .await
            .unwrap());
        let _ = f.snapshot().await;
        let repo = super::super::super::land::coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let before = f
            .state
            .db
            .git_repo_manifest(f.tenant.community(), &repo)
            .await
            .unwrap();
        super::super::super::authority::test_grants::give(
            &f.pool,
            f.tenant.community(),
            f.owner.public_key().as_bytes(),
            agent.public_key().as_bytes(),
            Some(&repo),
            "manage",
            None,
        )
        .await;
        for (needs, credited) in [(MemberRole::Member, "member"), (MemberRole::Admin, "admin")] {
            let serving = buzz_deletion::acquire_serving_write(
                &f.state.db,
                f.tenant.community(),
                "unbounded",
            )
            .await
            .unwrap();
            let verdict = super::super::super::land::land(
                &f.state,
                serving.lease(),
                super::super::super::land::Change {
                    kind: "push",
                    repo: &repo,
                    actor: agent.public_key().as_bytes(),
                    seen: before.as_deref(),
                    new: before.as_deref().unwrap(),
                    updates: &[],
                    brought: Some(&[]),
                    issuer_until: None,
                    virtual_grant: None,
                    notice: None,
                },
                async |_tx, authority| {
                    assert_eq!(authority.valid_until, None, "no deadline to fence");
                    let permitted = authority.role.is_some_and(|r| r.has_at_least(needs));
                    Ok(super::super::super::gate::Decision {
                        verdict: if permitted {
                            Ok(())
                        } else {
                            Err(vec![buzz_core::git_perms::Denial {
                                ref_name: "HEAD".into(),
                                reason: "role required".into(),
                            }])
                        },
                        counted: Default::default(),
                        heads: None,
                    })
                },
            )
            .await
            .unwrap();
            assert_eq!(verdict, Verdict::Landed, "{credited}, unbounded grant");
            let role: Option<String> = sqlx::query_scalar(
                "SELECT detail->>'role' FROM audit_log WHERE community_id = $1 \
             AND action = 'git_landed' AND object_id = $2 ORDER BY seq DESC LIMIT 1",
            )
            .bind(f.tenant.community().as_uuid())
            .bind(repo.to_string())
            .fetch_one(&f.pool)
            .await
            .unwrap();
            assert_eq!(
                role.as_deref(),
                Some(credited),
                "direct member, unbounded manage grant, needs {needs:?}"
            );
            serving.finish().await.unwrap();
        }
    }

    /// Seeds scan-tip-only, scan-governed-only and evidence-shows-quarantine,
    /// through the land: a secret in a commit below the tip of an ungoverned
    /// branch refuses the push, moves nothing, and upload-pack serves
    /// nothing it brought; the same history without it lands and is served.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_secret_anywhere_in_a_push_refuses_it() {
        use super::super::super::land::Verdict;
        let f = Fixture::new().await;
        let _ = f.snapshot().await;
        // Built at run time so no credential-shaped literal is in the source.
        let secret = ["AK", "IA", &"Q".repeat(16)].concat();
        let clean = "key = from the environment\n";
        for (branch, body, replaced, lands) in [
            (
                "refs/heads/scratch",
                format!("key = {secret}\n"),
                false,
                false,
            ),
            // A replace ref must not show the scan other bytes than the
            // ones the repository serves.
            (
                "refs/heads/masked",
                format!("key = {secret}\n"),
                true,
                false,
            ),
            ("refs/heads/clean", clean.into(), false, true),
        ] {
            let (push, parent) = super::super::super::hydrate::hydrate_for_write(
                &f.state.git_store,
                &f.tenant,
                &f.owner.public_key().to_hex(),
                &f.repo,
                super::super::super::hydrate::HydrationOptions {
                    pack_cache: &f.state.git_pack_cache,
                    scratch_dir: f.scratch.path(),
                    max_pack_bytes: 1024 * 1024,
                    max_repo_bytes: 2 * 1024 * 1024,
                },
            )
            .await
            .unwrap();
            let path = push.path();
            let file = path.join("blob");
            std::fs::write(&file, body).unwrap();
            let blob = git(path, &["hash-object", "-w", file.to_str().unwrap()]).await;
            std::fs::remove_file(&file).unwrap();
            let commit = |tree: String, parent: String, message: &'static str| async move {
                let id = [
                    "-c",
                    "user.name=scan",
                    "-c",
                    "user.email=scan@example.invalid",
                ];
                let mut args = id.to_vec();
                args.extend(["commit-tree", &tree, "-p", &parent, "-m", message]);
                git(path, &args).await.trim().to_string()
            };
            let main = git(path, &["rev-parse", "refs/heads/main"]).await;
            let main = main.trim().to_string();
            let mut tree = tokio::process::Command::new("git");
            tree.current_dir(path).arg("mktree");
            super::super::super::transport::harden_git_env(&mut tree);
            let mut tree = tree
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            tokio::io::AsyncWriteExt::write_all(
                tree.stdin.as_mut().unwrap(),
                format!("100644 blob {}\tconfig.txt\n", blob.trim()).as_bytes(),
            )
            .await
            .unwrap();
            drop(tree.stdin.take());
            let tree = String::from_utf8(tree.wait_with_output().await.unwrap().stdout).unwrap();
            let below = commit(tree.trim().to_string(), main, "add config").await;
            // The tip takes the file away again: only the commit below has it.
            let tip = commit(
                git(path, &["rev-parse", "refs/heads/main^{tree}"])
                    .await
                    .trim()
                    .to_string(),
                below,
                "remove config",
            )
            .await;
            git(path, &["update-ref", branch, &tip]).await;
            let mut refused = vec![branch.to_string()];
            if replaced {
                std::fs::write(&file, clean).unwrap();
                let mask = git(path, &["hash-object", "-w", file.to_str().unwrap()]).await;
                std::fs::remove_file(&file).unwrap();
                let replace = format!("refs/replace/{}", blob.trim());
                git(path, &["update-ref", &replace, mask.trim()]).await;
                refused.push(replace);
            }
            let before = f.snapshot().await.digest;
            let verdict = f.land_push(&push, &parent).await;
            if lands {
                assert_eq!(verdict, Verdict::Landed, "{branch}");
            } else {
                let denials = refused
                    .into_iter()
                    .map(|ref_name| buzz_core::git_perms::Denial {
                        ref_name,
                        reason: super::super::super::gate::SECRET_DETECTED.into(),
                    });
                assert_eq!(verdict, Verdict::Refused(denials.collect()), "{branch}");
            }
            // Seed evidence-shows-quarantine, at upload-pack: a fetch
            // wanting a refused push's tip is refused; the same fetch of a
            // landed tip is served its pack.
            f.assert_served(f.tenant.host(), &tip, lands, branch).await;
            if !lands {
                assert_eq!(f.snapshot().await.digest, before, "a refusal moves nothing");
            }
        }
    }

    /// The push door rejects a guest's ref update before the policy hook.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn receive_pack_requires_repository_write_access() {
        let f = Fixture::new().await;
        let community = f.tenant.community();
        let guest = Keys::generate();
        f.state
            .db
            .ensure_user(Scope::Home(community), guest.public_key().as_bytes())
            .await
            .unwrap();
        f.state
            .db
            .add_member(
                Scope::Channel(community, f.channel),
                guest.public_key().as_bytes(),
                MemberRole::Guest,
                Some(f.owner.public_key().as_bytes()),
            )
            .await
            .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        sqlx::query("UPDATE communities SET host = $1 WHERE id = $2")
            .bind(addr.to_string())
            .bind(community.as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        let mut state = (*f.state).clone();
        Arc::make_mut(&mut state.config).bind_addr = addr;
        let state = Arc::new(state);
        let policy = super::super::super::git_policy_router(state.clone())
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(listener, policy).await.unwrap() });
        let owner = f.owner.public_key().to_hex();
        let repo_url = format!("http://{addr}/git/{owner}/{}", f.repo);
        assert!(
            super::super::super::transport::authorize_git_read(
                &state.db,
                community,
                &guest.public_key(),
                &owner,
                &f.repo,
                true,
            )
            .await
            .is_ok(),
            "the guest has read authority",
        );
        let post = |key: &Keys, body: Vec<u8>| {
            Request::builder()
                .method("POST")
                .uri(format!("/git/{owner}/{}/git-receive-pack", f.repo))
                .header("host", addr.to_string())
                .header("authorization", token(key, "GET", &repo_url, None))
                .header("content-type", "application/x-git-receive-pack-request")
                .body(Body::from(body))
                .unwrap()
        };
        // A real ref update: a new branch `x` and the pack that brings it.
        let source = f.scratch.path().join("source");
        git(&source, &["checkout", "-q", "-b", "x", "main"]).await;
        git(&source, &["commit", "-q", "--allow-empty", "-m", "x"]).await;
        let tip = git(&source, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        let mut pack = std::process::Command::new("git");
        pack.current_dir(&source)
            .args(["pack-objects", "--stdout", "--revs"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let mut pack = pack.spawn().unwrap();
        std::io::Write::write_all(
            pack.stdin.as_mut().unwrap(),
            format!("{tip}\n^main\n").as_bytes(),
        )
        .unwrap();
        let pack = pack.wait_with_output().unwrap();
        assert!(pack.status.success() && pack.stdout.starts_with(b"PACK"));
        let line = format!("{} {tip} refs/heads/x\0report-status", "0".repeat(40));
        let mut update = format!("{:04x}{line}0000", line.len() + 4).into_bytes();
        update.extend_from_slice(&pack.stdout);
        let mut seen = Vec::new();
        for (who, key, body) in [
            ("stranger", Keys::generate(), b"0000".to_vec()),
            ("stranger updating a ref", Keys::generate(), update.clone()),
            ("guest updating a ref", guest.clone(), update),
            ("owner", f.owner.clone(), b"0000".to_vec()),
        ] {
            let response = super::super::super::transport::git_router(state.clone())
                .oneshot(post(&key, body))
                .await
                .unwrap();
            seen.push((who, response.status()));
        }
        server.abort();
        let receipts: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_log
             WHERE community_id = $1 AND actor_pubkey = $2 AND action = 'git_refused'",
        )
        .bind(community.as_uuid())
        .bind(guest.public_key().as_bytes())
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            (seen, receipts),
            (
                vec![
                    ("stranger", StatusCode::NOT_FOUND),
                    ("stranger updating a ref", StatusCode::NOT_FOUND),
                    ("guest updating a ref", StatusCode::NOT_FOUND),
                    ("owner", StatusCode::OK)
                ],
                0
            ),
            "(receive-pack statuses, guest refusal receipts)"
        );
    }

    /// As above, through receive-pack itself: `git push` of a branch whose
    /// secret sits below its tip is refused with the reason, moves nothing,
    /// and upload-pack serves nothing it brought; a clean push lands and is
    /// served.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn receive_pack_refuses_a_secret_and_serves_nothing_it_brought() {
        let f = Fixture::new().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        sqlx::query("UPDATE communities SET host = $1 WHERE id = $2")
            .bind(addr.to_string())
            .bind(f.tenant.community().as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        // The pre-receive hook calls the policy door on the relay's own address.
        let mut state = (*f.state).clone();
        Arc::make_mut(&mut state.config).bind_addr = addr;
        let state = Arc::new(state);
        let router = super::super::super::transport::git_router(state.clone())
            .merge(super::super::super::git_policy_router(state))
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let repo_url = format!(
            "http://{addr}/git/{}/{}",
            f.owner.public_key().to_hex(),
            f.repo
        );
        let auth = format!(
            "http.extraHeader=Authorization: {}",
            token(&f.owner, "GET", &repo_url, None)
        );
        git(
            f.scratch.path(),
            &["-c", &auth, "clone", &repo_url, "clone"],
        )
        .await;
        let clone = f.scratch.path().join("clone");
        let id = [
            "-c",
            "user.name=scan",
            "-c",
            "user.email=scan@example.invalid",
        ];
        // Built at run time so no credential-shaped literal is in the source.
        let secret = ["AK", "IA", &"Q".repeat(16)].concat();
        let example = ["AK", "IA", "IOSFODNN7EXAMPLE"].concat();
        let bucket = s3::Bucket::new(
            &std::env::var("BUZZ_TEST_S3_BUCKET").unwrap_or_else(|_| "buzz-git".into()),
            s3::Region::Custom {
                region: "us-east-1".into(),
                endpoint: std::env::var("BUZZ_TEST_S3_ENDPOINT").unwrap(),
            },
            s3::creds::Credentials::new(
                Some("buzz_dev"),
                Some("buzz_dev_secret"),
                None,
                None,
                None,
            )
            .unwrap(),
        )
        .unwrap()
        .with_path_style();
        let scratch = f.scratch.path().to_path_buf();
        let refused = |path: &str| {
            format!(
                "{} in {path} (blob ",
                super::super::super::gate::SECRET_DETECTED
            )
        };
        for (branch, path, body, lands, says) in [
            (
                "scratch",
                "config.txt",
                format!("key = {secret}\n"),
                false,
                refused("config.txt"),
            ),
            // A path is named escaped, so it can't break the report line.
            (
                "newline",
                "a\nb.txt",
                format!("key = {secret}\n"),
                false,
                refused("a\\nb.txt"),
            ),
            (
                "clean",
                "config.txt",
                "key = from the environment\n".to_string(),
                true,
                String::new(),
            ),
            (
                "long",
                "long.txt",
                "new content".to_string(),
                true,
                String::new(),
            ),
            (
                "example",
                "config.txt",
                format!("key = {example}\n"),
                true,
                String::new(),
            ),
        ] {
            git(&clone, &["checkout", "-q", "-B", branch, "origin/main"]).await;
            std::fs::write(clone.join(path), &body).unwrap();
            git(&clone, &["add", "--", path]).await;
            git(
                &clone,
                &[&id[..], &["commit", "-qm", "add config"]].concat(),
            )
            .await;
            let blob = git(&clone, &["rev-parse", &format!("HEAD:{path}")])
                .await
                .trim()
                .to_string();
            git(&clone, &["rm", "-q", "--", path]).await;
            git(
                &clone,
                &[&id[..], &["commit", "-qm", "remove config"]].concat(),
            )
            .await;
            if branch == "long" {
                for _ in 0..3 {
                    git(
                        &clone,
                        &[
                            &id[..],
                            &["commit", "--allow-empty", "-qm", "extend history"],
                        ]
                        .concat(),
                    )
                    .await;
                }
            }
            let tip = git(&clone, &["rev-parse", "HEAD"]).await.trim().to_string();
            let before = f.snapshot().await.digest;
            let packs_before = pack_keys(&bucket).await;
            let mut push = tokio::process::Command::new("git");
            push.current_dir(&clone)
                .args(["-c", &auth, "push", "--porcelain", "origin", branch]);
            super::super::super::transport::harden_git_env(&mut push);
            let pushed = push.output().await.unwrap();
            let said = String::from_utf8_lossy(&pushed.stdout);
            assert_eq!(pushed.status.success(), lands, "{branch}: {said}");
            if branch == "long" {
                let repo =
                    super::super::super::land::coordinate(&f.owner.public_key().to_hex(), &f.repo);
                let detail: serde_json::Value = sqlx::query_scalar(
                    "SELECT detail FROM audit_log WHERE community_id=$1 AND object_id=$2 AND action='git_landed' ORDER BY seq DESC LIMIT 1",
                ).bind(f.tenant.community().as_uuid()).bind(repo.to_string()).fetch_one(&f.pool).await.unwrap();
                assert_eq!(detail["updates"][0]["new"], tip);
                assert!(detail.get("brought").is_none());
                let mut tx = f
                    .state
                    .db
                    .begin_event_write_transaction(buzz_db::WriteScope::Community(
                        f.tenant.community(),
                    ))
                    .await
                    .unwrap();
                let excluded =
                    buzz_db::git_land::introducers(&mut tx, &repo, Some(&["f".repeat(40)]))
                        .await
                        .unwrap();
                assert!(excluded.contains(&f.owner.public_key().to_hex()));
            }
            if !lands {
                let ng: Vec<&str> = said.lines().filter(|l| l.starts_with('!')).collect();
                assert_eq!(ng.len(), 1, "{branch}: one refusal line: {said}");
                assert!(ng[0].contains(&says), "{branch}: names where: {said}");
                assert!(!said.contains(&secret), "{branch}: never echoes the secret");
                assert_eq!(f.snapshot().await.digest, before, "a refusal moves nothing");
                let stage: Option<String> = sqlx::query_scalar(
                    "SELECT detail->>'stage' FROM audit_log WHERE community_id = $1 \
                     AND action = 'git_refused' ORDER BY seq DESC LIMIT 1",
                )
                .bind(f.tenant.community().as_uuid())
                .fetch_optional(&f.pool)
                .await
                .unwrap();
                assert_eq!(stage.as_deref(), Some("scan"), "{branch}: refusal receipt");
            }
            assert_eq!(
                stored_since(&bucket, &packs_before, &scratch.join(branch), &blob).await,
                lands,
                "{branch}: the bucket holds what it brought only if it landed"
            );
            f.assert_served(&addr.to_string(), &tip, lands, branch)
                .await;
        }
        server.abort();
    }

    /// Every pack key in the test bucket.
    async fn pack_keys(bucket: &s3::Bucket) -> std::collections::BTreeSet<String> {
        let pages = bucket.list("packs/".into(), None).await.unwrap();
        pages
            .into_iter()
            .flat_map(|p| p.contents)
            .map(|o| o.key)
            .collect()
    }

    /// Whether a pack stored since `before` holds `blob`, read by indexing
    /// each new pack into a fresh bare repository at `scratch`.
    async fn stored_since(
        bucket: &s3::Bucket,
        before: &std::collections::BTreeSet<String>,
        scratch: &std::path::Path,
        blob: &str,
    ) -> bool {
        use tokio::io::AsyncWriteExt;
        git(
            scratch.parent().unwrap(),
            &["init", "-q", "--bare", scratch.to_str().unwrap()],
        )
        .await;
        for key in pack_keys(bucket).await.difference(before) {
            let bytes = bucket.get_object(key).await.unwrap().to_vec();
            let mut index = tokio::process::Command::new("git");
            index.current_dir(scratch).args(["index-pack", "--stdin"]);
            super::super::super::transport::harden_git_env(&mut index);
            index
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null());
            let mut index = index.spawn().unwrap();
            index.stdin.take().unwrap().write_all(&bytes).await.unwrap();
            assert!(index.wait().await.unwrap().success(), "{key} indexes");
        }
        let mut has = tokio::process::Command::new("git");
        has.current_dir(scratch).args(["cat-file", "-e", blob]);
        super::super::super::transport::harden_git_env(&mut has);
        has.status().await.unwrap().success()
    }

    /// A name announced as `<name>.git` is not a second door to `<name>`:
    /// a member refused on `r` is refused through the URL `r.git.git`, which
    /// moves nothing, so the repository's own writers still land. Ungoverned
    /// (the alias would be adopted) and governed (it would fork the cache).
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_dot_git_alias_reaches_no_other_repository() {
        let mut failures = Vec::new();
        for governed in [false, true] {
            let arm = if governed { "governed" } else { "ungoverned" };
            let f = Fixture::new().await;
            let owner = f.owner.public_key().to_hex();
            let announce = |name: &str, protect: bool| {
                let mut tags = vec![
                    Tag::parse(["d", name]).unwrap(),
                    Tag::parse(["buzz-channel", &f.channel.to_string()]).unwrap(),
                ];
                if protect {
                    tags.push(
                        Tag::parse(["buzz-protect", "refs/heads/main", "push:admin"]).unwrap(),
                    );
                }
                EventBuilder::new(Kind::Custom(30617), "")
                    .tags(tags)
                    .custom_created_at(nostr::Timestamp::from(
                        nostr::Timestamp::now().as_secs() + 5,
                    ))
                    .sign_with_keys(&f.owner)
                    .unwrap()
            };
            // `r` needs an admin for main; `r.git`, stored as before this
            // relay refused such names, has no rules.
            let alias = format!("{}.git", f.repo);
            for event in [announce(&f.repo, true), announce(&alias, false)] {
                f.state
                    .db
                    .insert_event(buzz_db::Scope::Home(f.tenant.community()), &event)
                    .await
                    .unwrap();
            }
            f.state
                .db
                .reserve_repo_name(Scope::Home(f.tenant.community()), &alias, &owner)
                .await
                .unwrap();
            if governed {
                let repo = super::super::super::land::coordinate(&owner, &f.repo);
                f.govern(
                    &f.owner,
                    &format!("rules:{repo}"),
                    &buzz_core::governance::ExpectedHead::Absent,
                    r#"{"version":1,"body":{"type":"rules","rules":[]}}"#,
                )
                .await;
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            sqlx::query("UPDATE communities SET host = $1 WHERE id = $2")
                .bind(addr.to_string())
                .bind(f.tenant.community().as_uuid())
                .execute(&f.pool)
                .await
                .unwrap();
            let mut state = (*f.state).clone();
            Arc::make_mut(&mut state.config).bind_addr = addr;
            let state = Arc::new(state);
            let router = super::super::super::transport::git_router(state.clone())
                .merge(super::super::super::git_policy_router(state))
                .into_make_service_with_connect_info::<std::net::SocketAddr>();
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let url = |name: &str| format!("http://{addr}/git/{owner}/{name}");
            let auth = |key: &Keys, url: &str| {
                format!(
                    "http.extraHeader=Authorization: {}",
                    token(key, "GET", url, None)
                )
            };
            // The owner uses the URL's usual `.git` form: the same repository.
            let repo_url = url(&alias);
            git(
                f.scratch.path(),
                &[
                    "-c",
                    &auth(&f.owner, &repo_url),
                    "clone",
                    &repo_url,
                    "clone",
                ],
            )
            .await;
            let clone = f.scratch.path().join("clone");
            git(&clone, &["checkout", "-q", "main"]).await;
            std::fs::write(clone.join("member.txt"), b"member\n").unwrap();
            git(&clone, &["add", "member.txt"]).await;
            git(
                &clone,
                &[
                    "-c",
                    "user.name=m",
                    "-c",
                    "user.email=m@example.invalid",
                    "commit",
                    "-qm",
                    "member",
                ],
            )
            .await;
            let pointer =
                super::super::super::manifest::pointer_key(f.tenant.community(), &owner, &f.repo);
            let cache = || async {
                f.state
                    .git_store
                    .get_pointer(&pointer)
                    .await
                    .unwrap()
                    .unwrap()
                    .1
            };
            let push = |key: &Keys, url: String| {
                let auth = auth(key, &url);
                let clone = clone.clone();
                async move {
                    let mut push = tokio::process::Command::new("git");
                    push.current_dir(&clone).args([
                        "-c",
                        &auth,
                        "push",
                        "--porcelain",
                        &url,
                        "main",
                    ]);
                    super::super::super::transport::harden_git_env(&mut push);
                    push.output().await.unwrap()
                }
            };
            let before = cache().await;
            // Control: the member may not move `r`'s main.
            let control = push(&f.maintainer, repo_url.clone()).await;
            if control.status.success() {
                failures.push(format!("{arm}: control: the member moved r's main"));
            }
            // The alias: the same push, through `r.git.git`.
            let attack = push(&f.maintainer, url(&format!("{alias}.git"))).await;
            if attack.status.success() {
                failures.push(format!(
                    "{arm}: the member's push through {alias}.git was accepted: {}",
                    String::from_utf8_lossy(&attack.stdout)
                ));
            }
            if cache().await != before {
                failures.push(format!("{arm}: the alias moved r's object-store pointer"));
            }
            // `r`'s own writer still lands, on `r`.
            let landed = push(&f.owner, repo_url.clone()).await;
            if !landed.status.success() {
                failures.push(format!(
                    "{arm}: the owner's push to r was refused: {}",
                    String::from_utf8_lossy(&landed.stderr)
                ));
            } else if cache().await == before {
                failures.push(format!("{arm}: the owner's push did not move r"));
            }
            server.abort();
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// The land, end to end against Postgres and MinIO: a refused push
    /// commits only its receipt, the object-store cache one land behind is
    /// advanced, a pointer written outside the land stops writes, and a
    /// re-announcement cannot move the repository to another channel.
    /// A community closed on its own (#10170), on a deployment that is not,
    /// admits only its roster to Git: the land reads the community's setting,
    /// not just the deployment flag. Mutation: judge with
    /// `!config.require_relay_membership` → the off-roster push lands → RED.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_members_only_community_lands_only_its_roster() {
        use super::super::super::land::Verdict;
        let f = Fixture::new().await;
        let community = f.tenant.community();
        assert!(!f.state.config.require_relay_membership);
        sqlx::query("UPDATE communities SET require_relay_membership = true WHERE id = $1")
            .bind(community.as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        // Adopt the seeded pointer, so the land's CAS has a version.
        let _ = f.snapshot().await;
        let push_as = async |key: &Keys| {
            let (push, parent) = super::super::super::hydrate::hydrate_for_write(
                &f.state.git_store,
                &f.tenant,
                &f.owner.public_key().to_hex(),
                &f.repo,
                super::super::super::hydrate::HydrationOptions {
                    pack_cache: &f.state.git_pack_cache,
                    scratch_dir: f.scratch.path(),
                    max_pack_bytes: 1024 * 1024,
                    max_repo_bytes: 2 * 1024 * 1024,
                },
            )
            .await
            .unwrap();
            git(
                push.path(),
                &["update-ref", "refs/heads/closed", "refs/heads/main"],
            )
            .await;
            f.land_push_as(key, &push, &parent).await
        };
        assert!(
            matches!(push_as(&f.member).await, Verdict::Refused(_)),
            "a channel admin off the roster lands nothing"
        );
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1,$2,'member')",
        )
        .bind(community.as_uuid())
        .bind(f.member.public_key().to_hex())
        .execute(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            push_as(&f.member).await,
            Verdict::Landed,
            "on the roster, the same push lands"
        );
    }

    /// Closing a community is serialized with Git lands. A land holding its
    /// decision makes the close wait, and finishes under the open setting it
    /// read; a land that arrives while a close drains waits for it and is
    /// judged closed. Mutation: drop the close's Git fence → the close
    /// returns under a held land, and a land judged open lands mid-close → RED.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn closing_a_community_is_serialized_with_its_lands() {
        use super::super::super::land::Verdict;
        use buzz_db::community_auth::MembershipPolicyOutcome;
        let f = Fixture::new().await;
        let community = f.tenant.community();
        let _ = f.snapshot().await;
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1,$2,'owner')",
        )
        .bind(community.as_uuid())
        .bind(f.owner.public_key().to_hex())
        .execute(&f.pool)
        .await
        .unwrap();
        let push_as = async |key: &Keys, branch: &str| {
            let (push, parent) = super::super::super::hydrate::hydrate_for_write(
                &f.state.git_store,
                &f.tenant,
                &f.owner.public_key().to_hex(),
                &f.repo,
                super::super::super::hydrate::HydrationOptions {
                    pack_cache: &f.state.git_pack_cache,
                    scratch_dir: f.scratch.path(),
                    max_pack_bytes: 1024 * 1024,
                    max_repo_bytes: 2 * 1024 * 1024,
                },
            )
            .await
            .unwrap();
            git(push.path(), &["update-ref", branch, "refs/heads/main"]).await;
            f.land_push_as(key, &push, &parent).await
        };
        let set = |closed: bool| {
            f.state.db.set_community_require_relay_membership(
                Scope::Home(community),
                f.tenant.host(),
                closed,
            )
        };
        let applied = |outcome| matches!(outcome, MembershipPolicyOutcome::Applied { .. });

        // A land holding its decision: the close waits for it.
        let (arrived, release) = crate::nip_fi_test_hooks::git_swap_hook::arm(community);
        let land = push_as(&f.member, "refs/heads/before-close");
        let close = async {
            arrived.await.unwrap();
            let close = set(true);
            tokio::pin!(close);
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(3), &mut close)
                    .await
                    .is_err(),
                "the close waits for a land that read the community open"
            );
            release.notify_one();
            close.await.unwrap()
        };
        let (landed, closed) = tokio::join!(land, close);
        assert_eq!(landed, Verdict::Landed, "a land decided open finishes");
        assert!(applied(closed));

        // A close holding the fence: the next land waits, then reads it closed.
        assert!(applied(set(false).await.unwrap()));
        let fence = format!("buzz_git_authority:{}", community.as_uuid());
        let close = set(true);
        let land = async {
            let held = async {
                while !sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype = 'advisory' \
                     AND granted AND mode = 'ExclusiveLock' AND objsubid = 1 \
                     AND ((classid::bigint << 32) | objid::bigint) = hashtextextended($1, 0))",
                )
                .bind(&fence)
                .fetch_one(&f.pool)
                .await
                .unwrap()
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(1), held)
                .await
                .expect("the close holds the Git community fence");
            push_as(&f.member, "refs/heads/during-close").await
        };
        let (closed, refused) = tokio::join!(close, land);
        assert!(applied(closed.unwrap()));
        assert!(
            matches!(refused, Verdict::Refused(_)),
            "a land behind the close is judged closed: {refused:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn the_land_decides_records_and_owns_the_commit_point() {
        use super::super::super::land::{committed_for_write, coordinate, Verdict};
        use super::super::super::manifest::pointer_key;
        use super::super::super::store::{CasOutcome, Precond};
        let f = Fixture::new().await;
        let options = || super::super::super::hydrate::HydrationOptions {
            pack_cache: &f.state.git_pack_cache,
            scratch_dir: f.scratch.path(),
            max_pack_bytes: 1024 * 1024,
            max_repo_bytes: 2 * 1024 * 1024,
        };
        let owner = f.owner.public_key().to_hex();
        let repo = coordinate(&owner, &f.repo);
        let community = f.tenant.community();
        let object = repo.to_string();
        let receipts = |action: &'static str| {
            let (pool, object) = (f.pool.clone(), object.clone());
            async move {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(*) FROM audit_log WHERE community_id = $1 AND action = $2 AND object_id = $3",
                )
                .bind(community.as_uuid())
                .bind(action)
                .bind(object)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };

        // A stranger's push is refused at the land; only its receipt commits.
        let before = f.snapshot().await.digest;
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &owner,
            &f.repo,
            options(),
        )
        .await
        .unwrap();
        git(
            push.path(),
            &["update-ref", "refs/heads/stranger", "refs/heads/main"],
        )
        .await;
        let stranger = Keys::generate();
        assert!(matches!(
            f.land_push_as(&stranger, &push, &parent).await,
            Verdict::Refused(_)
        ));
        assert_eq!(f.snapshot().await.digest, before, "a refusal moves nothing");
        assert_eq!(receipts("git_refused").await, 1);
        assert_eq!(receipts("git_landed").await, 0);

        // A stale precondition is a land refusal: decided after the role and
        // receipted, so a member learns only that it may not, and nothing moves.
        let stale = json!({"branch": "main", "expected_manifest": "0".repeat(64)});
        let (status, body) = f.call(&f.maintainer, Some(stale.clone()), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            f.call(&f.owner, Some(stale), None).await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            f.snapshot().await.digest,
            before,
            "a stale request moves nothing"
        );
        assert_eq!(receipts("git_refused").await, 3);
        assert_eq!(receipts("git_landed").await, 0);
        let stages: Vec<String> = sqlx::query_scalar(
            "SELECT detail->>'stage' FROM audit_log WHERE community_id = $1 AND object_id = $2",
        )
        .bind(community.as_uuid())
        .bind(&object)
        .fetch_all(&f.pool)
        .await
        .unwrap();
        assert_eq!(stages, ["land"; 3], "every land receipt names its stage");

        // A land whose cache write was lost leaves the cache one land behind.
        // The next writer builds on the row and leaves the cache for its own
        // land, which writes it under the serving lease.
        let a = f.snapshot().await;
        assert_eq!(f.set(&f.owner, "main", None).await.0, StatusCode::OK);
        assert_eq!(receipts("git_landed").await, 1);
        let b = f.snapshot().await;
        let pointer = pointer_key(f.tenant.community(), &owner, &f.repo);
        let behind = f
            .state
            .git_store
            .put_pointer(
                &pointer,
                a.digest.as_bytes(),
                Precond::IfMatch(b.etag.clone().expect("the cache exists")),
            )
            .await
            .unwrap();
        assert!(matches!(behind, CasOutcome::Won(_)));
        let (_, digest, _) = committed_for_write(&f.state, &f.tenant, &repo)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(digest, b.digest, "the row is the commit point");
        let cached = || async {
            let (_, cached) = f
                .state
                .git_store
                .get_pointer(&pointer)
                .await
                .unwrap()
                .unwrap();
            cached
        };
        assert_eq!(
            &cached().await[..],
            a.digest.as_bytes(),
            "reading the committed state writes nothing"
        );
        assert_eq!(f.set(&f.owner, "legacy", None).await.0, StatusCode::OK);
        let b = f.snapshot().await;
        assert_eq!(
            &cached().await[..],
            b.digest.as_bytes(),
            "the land caught the cache up"
        );
        assert_eq!(f.set(&f.owner, "main", None).await.0, StatusCode::OK);
        assert_eq!(receipts("git_landed").await, 3);

        // Re-announcing the repository in another channel moves no authority.
        let moved = EventBuilder::new(Kind::Custom(30617), "")
            .tags([
                Tag::parse(["d", &f.repo]).unwrap(),
                Tag::parse(["buzz-channel", &uuid::Uuid::new_v4().to_string()]).unwrap(),
            ])
            .custom_created_at(nostr::Timestamp::from(
                nostr::Timestamp::now().as_secs() + 5,
            ))
            .sign_with_keys(&f.owner)
            .unwrap();
        f.state
            .db
            .insert_event(buzz_db::Scope::Home(f.tenant.community()), &moved)
            .await
            .unwrap();
        // The land judges by the pinned channel, so the owner, an admin
        // there, still lands; the tag it just announced moved nothing.
        let stale = f.snapshot().await;
        let expected_manifest = stale.digest.clone();
        f.set_from(
            stale,
            SetDefaultBranch {
                branch: "legacy".into(),
                expected_manifest,
            },
        )
        .await
        .unwrap();
        let b = f.snapshot().await;
        assert_eq!(receipts("git_landed").await, 4);

        // A pointer written outside the land stops every write.
        let mut foreign = b.manifest.clone();
        foreign.parent = None;
        foreign.published_at = Some(b.manifest.published_at.unwrap_or(0) + 1);
        let key = f
            .state
            .git_store
            .put_manifest(&foreign.canonical_bytes().unwrap())
            .await
            .unwrap();
        let (etag, _) = f
            .state
            .git_store
            .get_pointer(&pointer)
            .await
            .unwrap()
            .unwrap();
        f.state
            .git_store
            .put_pointer(
                &pointer,
                key.strip_prefix("manifests/").unwrap().as_bytes(),
                Precond::IfMatch(etag),
            )
            .await
            .unwrap();
        let refused = committed_for_write(&f.state, &f.tenant, &repo)
            .await
            .err()
            .unwrap();
        assert_eq!(refused.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn prior_introducers_cannot_approve_a_promotion() {
        use super::super::super::land::{coordinate, Verdict};
        use buzz_core::governance::{Evidence, EvidenceBody};
        let f = Fixture::new().await;
        let owner = f.owner.public_key().to_hex();
        let repo = coordinate(&owner, &f.repo);
        let community = f.tenant.community();
        let auth = |keys: &Keys| crate::handlers::ingest::IngestAuth::Http {
            pubkey: keys.public_key(),
            scopes: vec![buzz_auth::Scope::ReposWrite],
            auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
            issuer: None,
        };
        let rules = r#"{"version":1,"body":{"type":"rules","rules":[{"id":"review","refs":["refs/heads/main"],"labels":{},"require":[{"type":"review","count":1,"group":null}]}]}}"#;
        f.govern(
            &f.owner,
            &format!("rules:{repo}"),
            &buzz_core::governance::ExpectedHead::Absent,
            rules,
        )
        .await;
        let _ = f.snapshot().await;
        let (f, owner, repo) = (&f, &owner, &repo);

        let hydrate = || async {
            super::super::super::hydrate::hydrate_for_write(
                &f.state.git_store,
                &f.tenant,
                owner,
                &f.repo,
                super::super::super::hydrate::HydrationOptions {
                    pack_cache: &f.state.git_pack_cache,
                    scratch_dir: f.scratch.path(),
                    max_pack_bytes: 4 * 1024 * 1024,
                    max_repo_bytes: 8 * 1024 * 1024,
                },
            )
            .await
            .unwrap()
        };
        let commit = |path: std::path::PathBuf, parent: String, msg: &'static str| async move {
            let oid = git(
                &path,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "commit-tree",
                    &format!("{parent}^{{tree}}"),
                    "-p",
                    &parent,
                    "-m",
                    msg,
                ],
            )
            .await;
            oid.trim().to_string()
        };
        let tip = |path: std::path::PathBuf, r: &'static str| async move {
            git(&path, &["rev-parse", r]).await.trim().to_string()
        };
        let approve = |keys: &Keys, head: &str, base: &str| {
            let event = Evidence {
                community: *community.as_uuid(),
                repo: repo.to_string(),
                git_ref: "refs/heads/main".into(),
                head: head.into(),
                base: base.into(),
                body: EvidenceBody::Approval { approved: true },
            }
            .builder()
            .unwrap()
            .sign_with_keys(keys)
            .unwrap();
            let (state, tenant, auth) = (f.state.clone(), f.tenant.clone(), auth(keys));
            async move {
                crate::handlers::ingest::ingest_event(&state, &tenant, event.clone(), auth)
                    .await
                    .unwrap();
            }
        };
        let (push, parent) = hydrate().await;
        let base = tip(push.path().into(), "refs/heads/main").await;
        let x = commit(push.path().into(), base.clone(), "x").await;
        git(push.path(), &["update-ref", "refs/heads/feat", &x]).await;
        assert_eq!(
            f.land_push_as(&f.maintainer, &push, &parent).await,
            Verdict::Landed
        );

        let (push, parent) = hydrate().await;
        git(push.path(), &["update-ref", "refs/heads/staging", &x]).await;
        assert_eq!(
            f.land_push_as(&f.member, &push, &parent).await,
            Verdict::Landed
        );

        let alias_receipt: serde_json::Value = sqlx::query_scalar(
            "SELECT detail FROM audit_log WHERE community_id=$1 AND object_id=$2 AND action='git_landed' ORDER BY seq DESC LIMIT 1",
        ).bind(community.as_uuid()).bind(repo.to_string()).fetch_one(&f.pool).await.unwrap();
        assert_eq!(alias_receipt["updates"][0]["ref"], "refs/heads/staging");
        assert_eq!(
            alias_receipt["brought"],
            serde_json::json!([]),
            "an alias adds no commits to the repository"
        );

        let (push, parent) = hydrate().await;
        git(push.path(), &["update-ref", "refs/heads/main", &x]).await;
        approve(&f.maintainer, &x, &base).await;
        assert!(
            matches!(
                f.land_push_as(&f.owner, &push, &parent).await,
                Verdict::Refused(_)
            ),
            "the original introducer cannot approve a promotion"
        );
        let add_reviewer = || async {
            let key = Keys::generate();
            f.state
                .db
                .ensure_user(Scope::Home(community), key.public_key().as_bytes())
                .await
                .unwrap();
            f.state
                .db
                .add_member(
                    buzz_db::Scope::Channel(community, f.channel),
                    key.public_key().as_bytes(),
                    MemberRole::Admin,
                    Some(f.owner.public_key().as_bytes()),
                )
                .await
                .unwrap();
            key
        };
        // An old push without OIDs conservatively disqualifies this reviewer.
        let legacy = add_reviewer().await;
        buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(f.pool.clone()))
            .log(buzz_audit::NewAuditEntry {
                community_id: community,
                action: buzz_audit::AuditAction::GitLanded,
                actor_pubkey: Some(legacy.public_key().to_bytes().to_vec()),
                object_id: Some(repo.to_string()),
                detail: serde_json::json!({"kind": "push"}),
            })
            .await
            .unwrap();
        approve(&legacy, &x, &base).await;
        assert!(matches!(
            f.land_push_as(&f.owner, &push, &parent).await,
            Verdict::Refused(_)
        ));
        approve(&f.member, &x, &base).await;
        assert_eq!(
            f.land_push_as(&f.owner, &push, &parent).await,
            Verdict::Landed,
            "the alias creator can approve"
        );

        let reviewer = add_reviewer().await;
        let (push, parent) = hydrate().await;
        let y = commit(push.path().into(), x.clone(), "new staging work").await;
        git(push.path(), &["update-ref", "refs/heads/staging", &y]).await;
        assert_eq!(
            f.land_push_as(&f.member, &push, &parent).await,
            Verdict::Landed
        );
        let (push, parent) = hydrate().await;
        git(push.path(), &["update-ref", "refs/heads/main", &y]).await;
        approve(&f.member, &y, &x).await;
        assert!(
            matches!(
                f.land_push_as(&f.owner, &push, &parent).await,
                Verdict::Refused(_)
            ),
            "a member who adds a commit cannot approve its promotion"
        );
        // Remove the only ref reaching y, then point a fresh ref back at it.
        // Fetch from the previous workspace so the object is available to push.
        let (remove, parent) = hydrate().await;
        git(remove.path(), &["update-ref", "-d", "refs/heads/staging"]).await;
        assert_eq!(
            f.land_push_as(&f.owner, &remove, &parent).await,
            Verdict::Landed
        );
        let (restore, parent) = hydrate().await;
        git(
            restore.path(),
            &["fetch", push.path().to_str().unwrap(), &y],
        )
        .await;
        git(restore.path(), &["update-ref", "refs/heads/restored", &y]).await;
        assert_eq!(
            f.land_push_as(&reviewer, &restore, &parent).await,
            Verdict::Landed
        );
        let restored: serde_json::Value = sqlx::query_scalar(
            "SELECT detail FROM audit_log WHERE community_id=$1 AND object_id=$2 AND action='git_landed' ORDER BY seq DESC LIMIT 1",
        ).bind(community.as_uuid()).bind(repo.to_string()).fetch_one(&f.pool).await.unwrap();
        assert_eq!(restored["updates"][0]["ref"], "refs/heads/restored");
        assert_eq!(restored["brought"], serde_json::json!([y]));

        // Build a history larger than the production limit in a single Git process.
        let (push, parent) = hydrate().await;
        let mut history = String::new();
        for n in 0..10_001 {
            use std::fmt::Write;
            writeln!(
                history,
                "commit refs/heads/feat\ncommitter T <t@example.invalid> {} +0000\ndata 1\nx",
                1_000_000_000 + n
            )
            .unwrap();
            if n == 0 {
                writeln!(history, "from {x}").unwrap();
            }
            history.push('\n');
        }
        let mut import = tokio::process::Command::new("git");
        import
            .current_dir(push.path())
            .args(["fast-import", "--quiet"])
            .stdin(std::process::Stdio::piped());
        super::super::super::transport::harden_git_env(&mut import);
        let mut child = import.spawn().unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut child.stdin.take().unwrap(), history.as_bytes())
            .await
            .unwrap();
        assert!(child.wait().await.unwrap().success());
        let tip = tip(push.path().into(), "refs/heads/feat").await;
        assert_eq!(
            f.land_push_as(&reviewer, &push, &parent).await,
            Verdict::Landed
        );
        let recorded: bool = sqlx::query_scalar(
            "SELECT detail ? 'brought' FROM audit_log WHERE community_id=$1 AND object_id=$2 AND action='git_landed' ORDER BY seq DESC LIMIT 1",
        ).bind(community.as_uuid()).bind(repo.to_string()).fetch_one(&f.pool).await.unwrap();
        assert!(!recorded);

        let (alias, parent) = hydrate().await;
        git(alias.path(), &["update-ref", "refs/heads/long-alias", &tip]).await;
        let after = super::super::super::cas_publish::snapshot_workspace(alias.path())
            .await
            .unwrap();
        let updates =
            super::super::super::land::ref_updates(alias.path(), &parent.parent.refs, &after.refs)
                .await;
        let attribution = super::super::super::introducers::read(
            alias.path(),
            &parent.parent.refs,
            &after.refs,
            &updates,
        )
        .await
        .unwrap();
        assert_eq!(attribution.brought, Some(vec![]));
        assert!(
            attribution.per_ref.is_none(),
            "a new ref also uses the conservative reviewer fallback"
        );
        assert_eq!(
            f.land_push_as(&f.owner, &alias, &parent).await,
            Verdict::Landed
        );

        let alias_receipt: serde_json::Value = sqlx::query_scalar(
            "SELECT detail FROM audit_log WHERE community_id=$1 AND object_id=$2 AND action='git_landed' ORDER BY seq DESC LIMIT 1",
        ).bind(community.as_uuid()).bind(repo.to_string()).fetch_one(&f.pool).await.unwrap();
        assert_eq!(alias_receipt["updates"][0]["ref"], "refs/heads/long-alias");
        assert_eq!(alias_receipt["brought"], serde_json::json!([]));

        let (push, parent) = hydrate().await;
        git(push.path(), &["update-ref", "refs/heads/main", &tip]).await;
        // The member only pushed unrelated work. Both prior pushers are excluded.
        for prior in [&reviewer, &f.member] {
            approve(prior, &tip, &x).await;
            assert!(matches!(
                f.land_push_as(&f.owner, &push, &parent).await,
                Verdict::Refused(_)
            ));
        }
        approve(&add_reviewer().await, &tip, &x).await;
        assert_eq!(
            f.land_push_as(&f.owner, &push, &parent).await,
            Verdict::Landed
        );
    }

    #[derive(Default)]
    struct VecLandTracer(std::sync::Mutex<Vec<buzz_conformance::git_land::LandStep>>);

    impl buzz_conformance::git_land::LandTracer for VecLandTracer {
        fn record(&self, step: buzz_conformance::git_land::LandStep) {
            self.0.lock().unwrap().push(step);
        }
    }

    impl VecLandTracer {
        fn take(&self) -> Vec<buzz_conformance::git_land::LandStep> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    /// The governed land, end to end on real relay traces: a rule written
    /// through governance ingress refuses an unapproved push (receipted,
    /// nothing moves), an approval signed through evidence ingress lands it,
    /// and each recorded trace passes `check_land_trace` while the same trace
    /// with one fact broken fails it.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn governed_land_traces_check_against_the_land_model() {
        use super::super::super::land::{coordinate, Verdict};
        use buzz_conformance::git_land::{check_land_trace, LandAction};
        use buzz_core::governance::{Evidence, EvidenceBody};
        let mut f = Fixture::new().await;
        let tracer = Arc::new(VecLandTracer::default());
        let mut state = (*f.state).clone();
        state.land_tracer = tracer.clone();
        f.state = Arc::new(state);
        let owner = f.owner.public_key().to_hex();
        let repo = coordinate(&owner, &f.repo);
        let auth = |keys: &Keys| crate::handlers::ingest::IngestAuth::Http {
            pubkey: keys.public_key(),
            scopes: vec![buzz_auth::Scope::ReposWrite],
            auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
            issuer: None,
        };
        let rules = r#"{"version":1,"body":{"type":"rules","rules":[{"id":"review","refs":["refs/heads/main"],"labels":{},"require":[{"type":"review","count":1,"group":null}]}]}}"#;
        let command = buzz_core::governance::command_builder(
            *f.tenant.community().as_uuid(),
            &format!("rules:{repo}").parse().unwrap(),
            &buzz_core::governance::ExpectedHead::Absent,
            rules,
        )
        .unwrap()
        .sign_with_keys(&f.owner)
        .unwrap();
        crate::handlers::ingest::ingest_event(&f.state, &f.tenant, command, auth(&f.owner))
            .await
            .unwrap();

        let options = super::super::super::hydrate::HydrationOptions {
            pack_cache: &f.state.git_pack_cache,
            scratch_dir: f.scratch.path(),
            max_pack_bytes: 1024 * 1024,
            max_repo_bytes: 2 * 1024 * 1024,
        };
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &owner,
            &f.repo,
            options,
        )
        .await
        .unwrap();
        let base = git(push.path(), &["rev-parse", "refs/heads/main"]).await;
        let base = base.trim().to_string();
        let tip = git(
            push.path(),
            &[
                "-c",
                "user.name=land",
                "-c",
                "user.email=land@example.invalid",
                "commit-tree",
                "refs/heads/main^{tree}",
                "-p",
                &base,
                "-m",
                "governed",
            ],
        )
        .await;
        let tip = tip.trim().to_string();
        git(push.path(), &["update-ref", "refs/heads/main", &tip]).await;
        let required = ["decide", "receipt"];

        // Seed no-receipt-on-refusal: unapproved, refused, receipted.
        let before = f.snapshot().await.digest;
        assert!(matches!(
            f.land_push_as(&f.owner, &push, &parent).await,
            Verdict::Refused(_)
        ));
        assert_eq!(f.snapshot().await.digest, before, "a refusal moves nothing");
        let refused = tracer.take();
        check_land_trace(&refused, &required).unwrap();
        assert!(!refused.iter().any(|s| s.action.kind() == "land"));

        // An approval of exactly this tip on this target, through ingress.
        let approval = Evidence {
            community: *f.tenant.community().as_uuid(),
            repo: repo.to_string(),
            git_ref: "refs/heads/main".into(),
            head: tip.clone(),
            base: base.clone(),
            body: EvidenceBody::Approval { approved: true },
        }
        .builder()
        .unwrap()
        .sign_with_keys(&f.member)
        .unwrap();
        crate::handlers::ingest::ingest_event(&f.state, &f.tenant, approval, auth(&f.member))
            .await
            .unwrap();
        // The push is independently approved. Its durable receipt must credit the
        // ultimate controller even when the immediate grant issuer is an agent.
        // A historical contributor whose graph later became cyclic excludes its
        // own keys; an independently approved change must still land.
        let former = Keys::generate();
        let peer = Keys::generate();
        f.add(&former).await;
        f.add(&peer).await;
        buzz_audit::AuditService::new(buzz_db::AuditLog::from_pool(f.pool.clone()))
            .log(buzz_audit::NewAuditEntry {
                community_id: f.tenant.community(),
                action: buzz_audit::AuditAction::GitLanded,
                actor_pubkey: Some(former.public_key().to_bytes().to_vec()),
                object_id: Some(repo.to_string()),
                detail: serde_json::json!({"kind":"push","brought":[tip]}),
            })
            .await
            .unwrap();
        for (child, parent) in [(&former, &peer), (&peer, &former)] {
            assert!(f
                .state
                .db
                .set_agent_owner(
                    Scope::Home(f.tenant.community()),
                    child.public_key().as_bytes(),
                    parent.public_key().as_bytes()
                )
                .await
                .unwrap());
        }
        let agent = Keys::generate();
        let middle = Keys::generate();
        f.add(&agent).await;
        f.add(&middle).await;
        for (child, parent) in [(&agent, &middle), (&middle, &f.owner)] {
            assert!(f
                .state
                .db
                .set_agent_owner(
                    Scope::Home(f.tenant.community()),
                    child.public_key().as_bytes(),
                    parent.public_key().as_bytes()
                )
                .await
                .unwrap());
        }
        assert_eq!(
            f.land_push_as(&agent, &push, &parent).await,
            Verdict::Landed
        );
        let landed = tracer.take();
        check_land_trace(&landed, &["decide", "land", "receipt"]).unwrap();

        // Seed receipt-omits-evidence: the durable receipt names the
        // approval the decision counted.
        let counted = landed
            .iter()
            .find_map(|s| match &s.action {
                LandAction::Decide { evidence, .. } => Some(evidence.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(counted.len(), 1, "the decision counted the approval");
        let stored: Vec<String> = sqlx::query_scalar(
            "SELECT jsonb_array_elements_text(detail->'counted'->'refs/heads/main'->'evidence') \
             FROM audit_log WHERE community_id = $1 AND action = 'git_landed' AND object_id = $2",
        )
        .bind(f.tenant.community().as_uuid())
        .bind(repo.to_string())
        .fetch_all(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            stored,
            counted.iter().map(|o| o.0.clone()).collect::<Vec<_>>()
        );

        // The receipt names whom the push was for and the rules in force.
        let (principal, rules_head, rules_in_force): (String, Option<String>, String) =
            sqlx::query_as(
                "SELECT l.detail->>'for', l.detail->'heads'->>'rules', \
                   (SELECT g.detail->'state'->>'id' FROM audit_log g WHERE g.community_id = $1 \
                    AND g.action = 'governance_changed' AND g.detail->>'document' = $3 \
                    ORDER BY g.seq DESC LIMIT 1) \
                 FROM audit_log l WHERE l.community_id = $1 AND l.action = 'git_landed' \
                 AND l.object_id = $2 ORDER BY l.seq DESC LIMIT 1",
            )
            .bind(f.tenant.community().as_uuid())
            .bind(repo.to_string())
            .bind(format!("rules:{repo}"))
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(principal, owner);
        assert_eq!(rules_head.as_deref(), Some(rules_in_force.as_str()));

        // The checker sees a broken fact in this same real trace.
        let broken = |edit: &dyn Fn(&mut LandAction) -> bool| {
            let mut t = landed.clone();
            assert!(t.iter_mut().any(|s| edit(&mut s.action)), "nothing edited");
            check_land_trace(&t, &["decide", "land", "receipt"]).is_err()
        };
        assert!(
            broken(&|a| match a {
                LandAction::Decide { read_version, .. } => {
                    *read_version += 1;
                    true
                }
                _ => false,
            }),
            "authority-at-receive: decided on other authority than it landed on"
        );
        assert!(
            broken(&|a| match a {
                LandAction::Receipt { evidence, .. } => {
                    evidence.clear();
                    true
                }
                _ => false,
            }),
            "receipt-omits-evidence"
        );
        assert!(
            broken(&|a| match a {
                LandAction::Decide { valid_until, .. } => {
                    *valid_until = Some(0);
                    true
                }
                _ => false,
            }),
            "expiry-at-read: landed after the authority lapsed"
        );
        let mut dropped = refused.clone();
        dropped.retain(|s| s.action.kind() != "receipt");
        assert!(
            check_land_trace(&dropped, &required).is_err(),
            "no-receipt-on-refusal"
        );
    }

    struct UnavailableReplayGuard;

    impl buzz_auth::Nip98ReplayGuard for UnavailableReplayGuard {
        fn try_mark_in_scope<'a>(
            &'a self,
            _scope: &'a str,
            _event_id: &'a nostr::EventId,
            _ttl_secs: u64,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<bool, buzz_auth::AuthError>> + Send + 'a>,
        > {
            Box::pin(async {
                Err(buzz_auth::AuthError::Nip98Invalid(
                    "injected backend failure".into(),
                ))
            })
        }
    }

    /// A default-branch change commits with its kind:30618 or not at all,
    /// and a change that leaves HEAD as it is announces nothing.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn default_branch_notice_commits_with_the_change() {
        use super::super::super::manifest_event::notice_hooks;
        let f = Fixture::new().await;
        let community = f.tenant.community();
        let receipts = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM audit_log WHERE community_id = $1 \
                 AND action = 'git_landed' AND object_id = $2",
            )
            .bind(community.as_uuid())
            .bind(format!(
                "30617:{}:{}",
                f.owner.public_key().to_hex(),
                f.repo
            ))
            .fetch_one(&f.pool)
            .await
            .unwrap()
        };
        let before = f.snapshot().await;
        let previous = notice_hooks::ref_states(&f.state, community, &f.repo).await;

        notice_hooks::fail(community, true);
        let (status, body) = f.set(&f.owner, "main", None).await;
        notice_hooks::fail(community, false);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(
            !body.to_string().contains("retry"),
            "nothing committed: {body}"
        );
        let after = f.snapshot().await;
        assert_eq!(
            after.digest, before.digest,
            "the default branch is as it was"
        );
        assert_eq!(after.manifest.head, "refs/heads/legacy");
        assert_eq!(receipts().await, 0, "the receipt rolled back with it");
        assert_eq!(
            notice_hooks::ref_states(&f.state, community, &f.repo).await,
            previous,
            "the effective notice is the previous one"
        );

        let (status, body) = f.set(&f.owner, "main", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["changed"], true);
        let notices = notice_hooks::ref_states(&f.state, community, &f.repo).await;
        assert_eq!(
            notices.len(),
            previous.len() + 1,
            "one notice for the change"
        );
        assert_eq!(
            notice_hooks::tag(&notices[0], "HEAD").as_deref(),
            Some("ref: refs/heads/main"),
            "the effective notice shows the new HEAD"
        );

        let (status, body) = f.set(&f.owner, "main", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["changed"], false);
        assert_eq!(
            notice_hooks::ref_states(&f.state, community, &f.repo).await,
            notices,
            "a change that leaves HEAD as it is announces nothing"
        );
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn default_branch_replay_outage_and_deletion_fail_closed() {
        let mut f = Fixture::new().await;
        let before = f.snapshot().await.digest;
        let original = f.state.clone();
        let mut state = (*original).clone();
        state.nip98_replay = Arc::new(UnavailableReplayGuard);
        f.state = Arc::new(state);
        for body in [
            None,
            Some(json!({"branch":"main", "expected_manifest":before})),
        ] {
            let (status, body) = f.call(&f.owner, body, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
            assert!(body.to_string().contains("replay check unavailable"));
        }
        assert_eq!(f.snapshot().await.digest, before);
        f.state = original;
        // Enter the deletion executor's transaction scope in this disposable
        // fixture; the DB correctly rejects unfenced ad-hoc state changes.
        let mut tx = f.pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('buzz.deletion_executor_community', $1, true), set_config('buzz.deletion_fence_generation', '0', true)")
            .bind(f.tenant.community().to_string())
            .execute(&mut *tx).await.unwrap();
        sqlx::query("UPDATE communities SET deletion_state = 'quiescing' WHERE id = $1")
            .bind(f.tenant.community().as_uuid())
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_ne!(f.set(&f.owner, "main", None).await.0, StatusCode::OK);
        assert_eq!(f.snapshot().await.digest, before);
    }

    // ── NIP-FI state re-read: denied assertion does NOT advance stored digest ─
    //
    // Verifies that a POST to `set_default_branch` denied by NIP-FI admission
    // (key mismatch) leaves the stored snapshot digest unchanged.
    //
    // Proof structure:
    //   1. Snapshot the current digest before any NIP-FI requests.
    //   2. POST with a key-mismatch assertion (assertion key ≠ NIP-98 key) →
    //      403 EvidenceRejected.  The handler is never reached.
    //   3. POST with an invalid proof (syntactically malformed token) →
    //      403 EvidenceRejected.  The handler is never reached.
    //   4. Re-read the snapshot → digest is unchanged.
    //   5. POST with a same-key assertion (admission passes) → 200 OK (changed/not-changed).
    //   6. Re-read the snapshot → digest IS advanced if changed=true.
    //
    // This is the NIP-FI denial-no-write witness.  Source ordering at
    // settings.rs:189-207 supports current correctness; this test is the
    // regression guard.
    //
    // Falsifying mutation: call `DefaultBranchSnapshot::set` before NIP-FI
    // admission check → denied requests would modify stored state →
    // digest changes → step 4 assertion fires.
    //
    // Uses `build_router` (not `git_router`) so NIP-FI admission is exercised
    // at the router level.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn nip_fi_denied_assertion_does_not_advance_snapshot_digest() {
        let f = Fixture::new().await;
        let snapshot_before = f.snapshot().await;
        let digest_before = snapshot_before.digest.clone();

        // ── Inject NIP-FI Enforce + static verifier into the fixture state ──
        let enforced_state = nip_fi_state(&f.state, buzz_auth::NipFiMode::Enforce);
        let mint_assertion =
            |pubkey_hex: &str| mint(pubkey_hex, None, chrono::Utc::now().timestamp() + 600);

        // Helper: build a NIP-98 POST token for the settings endpoint.
        let settings_path = f.path();
        let settings_url = format!("http://{}{settings_path}", f.tenant.host());
        let post_body =
            serde_json::json!({"branch": "main", "expected_manifest": digest_before}).to_string();
        let post_body_bytes = post_body.as_bytes();

        let build_post_request = |auth_token: String, assertion: Option<String>| {
            let mut builder = Request::builder()
                .method("POST")
                .uri(&settings_path)
                .header("host", f.tenant.host())
                .header("authorization", auth_token)
                .header("content-type", "application/json");
            if let Some(a) = assertion {
                builder = builder.header(buzz_auth::CLIENT_ATTACHED_HEADER, format!("Bearer {a}"));
            }
            builder
                .body(Body::from(post_body_bytes.to_vec()))
                .expect("build request")
        };

        // ── Step 2: key-mismatch assertion (key_a vs key_owner) → 403 ────────
        let key_a = Keys::generate(); // assertion identity ≠ NIP-98 signer
        let assertion_key_a = mint_assertion(&key_a.public_key().to_hex());
        // NIP-98 signed by owner (f.owner), assertion claims key_a — mismatch.
        let mismatch_token = token(&f.owner, "POST", &settings_url, Some(&post_body));
        let (status_mismatch, body_mismatch) = response(
            crate::router::build_router(Arc::clone(&enforced_state))
                .oneshot(build_post_request(mismatch_token, Some(assertion_key_a)))
                .await
                .expect("router oneshot"),
        )
        .await;
        assert_eq!(
            status_mismatch,
            StatusCode::FORBIDDEN,
            "Key-mismatch assertion MUST deny 403 (AuthorizationDenied). \
             The handler must NOT be reached."
        );
        assert_eq!(
            body_mismatch["error"].as_str().unwrap_or(""),
            "authorization denied\n",
            "Key-mismatch 403 body MUST be exact 'authorization denied\\n'. \
             Falsifying mutation: remove key-pairing check → handler reached → \
             different body."
        );

        // ── Step 3: malformed token → 403 EvidenceRejected ───────────────────
        let bad_token = "Nostr !!!bad!!!".to_string();
        let assertion_owner = mint_assertion(&f.owner.public_key().to_hex());
        let (status_malformed, body_malformed) = response(
            crate::router::build_router(Arc::clone(&enforced_state))
                .oneshot(build_post_request(bad_token, Some(assertion_owner.clone())))
                .await
                .expect("router oneshot"),
        )
        .await;
        assert_eq!(
            status_malformed,
            StatusCode::FORBIDDEN,
            "Malformed NIP-98 token MUST deny 403 (EvidenceRejected). \
             The handler must NOT be reached."
        );
        assert_eq!(
            body_malformed["error"].as_str().unwrap_or(""),
            "evidence rejected\n",
            "Malformed NIP-98 token 403 body MUST be exact 'evidence rejected\\n'. \
             Falsifying mutation: remap EvidenceRejected to MissingEvidence → \
             returns 401 instead of 403."
        );

        // ── Step 3b: wrong-payload-hash token → 403 EvidenceRejected ─────────
        // Same key (owner) + valid owner assertion + NIP-98 token whose
        // payload hash is computed from a DIFFERENT body ("wrong body"), but
        // the request sends `post_body_bytes`.  `admit_nip_fi_http` verifies the
        // payload tag before reaching the handler: hash mismatch → EvidenceRejected
        // 403.
        //
        // This is the isolated wrong-payload-hash witness.  It proves the hash
        // check fires independently of key pairing.
        //
        // Falsifying mutation: remove payload-hash verification from
        // `make_nip98_closure_for_admission` → wrong-hash token passes →
        // handler reached → non-403 result.
        let wrong_hash_token = token(
            &f.owner,
            "POST",
            &settings_url,
            Some("wrong body for hash mismatch"),
        );
        let assertion_owner_3b = mint_assertion(&f.owner.public_key().to_hex());
        let (status_wrong_hash, body_wrong_hash) = response(
            crate::router::build_router(Arc::clone(&enforced_state))
                .oneshot(build_post_request(
                    wrong_hash_token,
                    Some(assertion_owner_3b),
                ))
                .await
                .expect("router oneshot"),
        )
        .await;
        assert_eq!(
            status_wrong_hash,
            StatusCode::FORBIDDEN,
            "Wrong-hash NIP-98 POST MUST deny 403 (EvidenceRejected). \
             Token payload hash is bound to 'wrong body for hash mismatch', \
             but actual request body is post_body_bytes — hash mismatch. \
             Falsifying mutation: remove payload-hash check → handler reached."
        );
        assert_eq!(
            body_wrong_hash["error"].as_str().unwrap_or(""),
            "evidence rejected\n",
            "Wrong-hash 403 body MUST be exact 'evidence rejected\\n'. \
             Falsifying mutation: remap payload-hash EvidenceRejected → handler \
             reached → different body."
        );

        // ── Step 4: digest unchanged after all three denials ─────────────────
        // Three NIP-FI denials (key-mismatch, malformed, wrong-hash) MUST NOT
        // advance the stored snapshot digest.  All three are stopped before the
        // handler runs.
        let digest_after_denials = f.snapshot().await.digest;
        assert_eq!(
            digest_after_denials, digest_before,
            "Snapshot digest MUST be unchanged after NIP-FI denials. \
             Key-mismatch, malformed-token, and wrong-hash denials must NOT advance \
             stored state.  Falsifying mutation: call set_default_branch before \
             NIP-FI check → digest changes."
        );

        // ── Step 5: owner POST → 200 OK, changed=true, new digest ──────────────
        // Owner NIP-98 + owner assertion → pairing passes → handler reached.
        // The land authorizes admins of the repository's channel;
        // the fixture makes `f.owner` the channel's owner, so the request is
        // authorized.  The POST requests `branch: "main"`,
        // which exists in the seeded git store, so `set_default_branch` runs and
        // returns `changed: true` with a new HEAD digest.
        //
        // Falsifying mutation A: remove NIP-FI admission from the settings handler
        //   → the mismatched-key token above would have reached the handler (the outer
        //   guard verifies but does not pair keys; malformed tokens stay rejected there)
        //   → set_default_branch called → Step 4's assert_eq!(digest)
        //   fires before we get here.
        // Falsifying mutation B: always-deny pairing → 403 AuthorizationDenied →
        //   status != 200 → Step-5 assert_eq!(status_ok, OK) fires.
        let owner_token = token(&f.owner, "POST", &settings_url, Some(&post_body));
        let assertion_owner_step5 = mint_assertion(&f.owner.public_key().to_hex());
        let (status_ok, body_ok) = response(
            crate::router::build_router(Arc::clone(&enforced_state))
                .oneshot(build_post_request(owner_token, Some(assertion_owner_step5)))
                .await
                .expect("router oneshot"),
        )
        .await;
        assert_eq!(
            status_ok,
            StatusCode::OK,
            "Owner POST with valid NIP-FI assertion MUST return 200. \
             the land authorizes the repo author; the seeded 'main' \
             branch exists and expected_manifest matches digest_before. \
             If 403: NIP-FI key-pairing or the land is denying the owner. \
             If 401: NIP-FI outer guard is wrongly denying a valid assertion."
        );
        let ok_json: serde_json::Value = body_ok.clone();
        assert_eq!(
            ok_json.get("changed").and_then(|v| v.as_bool()),
            Some(true),
            "Owner POST 200 body MUST contain changed=true (branch was updated to 'main'). \
             Falsifying mutation: set_default_branch never called → changed=false."
        );

        // ── Step 6: digest changed after successful owner POST ────────────────
        let after_ok = f.snapshot().await;
        assert_eq!(
            after_ok.manifest.head, "refs/heads/main",
            "Owner POST MUST persist HEAD = refs/heads/main"
        );
        assert_eq!(
            after_ok.manifest.parent.as_ref(),
            Some(&digest_before),
            "Owner POST MUST link the new manifest to the pre-POST digest"
        );
        let digest_after_ok = after_ok.digest;
        assert_ne!(
            digest_after_ok, digest_before,
            "Digest MUST change after successful owner POST (branch updated to 'main'). \
             The three denials above left digest_before unchanged; the owner POST \
             updated the branch → new digest. \
             Falsifying mutation: set_default_branch skipped → digest unchanged."
        );
    }
    #[tokio::test]
    #[ignore = "requires PostgreSQL, Redis and MinIO"]
    async fn channel_metadata_cannot_weaken_a_label_scoped_land_rule() {
        use super::super::super::land::{coordinate, Verdict};
        use buzz_core::governance::{command_builder, ExpectedHead};
        let f = Fixture::new().await;
        let owner = f.owner.public_key().to_hex();
        let repo = coordinate(&owner, &f.repo);
        sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'admin') ON CONFLICT (community_id,pubkey) DO UPDATE SET role='admin'")
            .bind(f.tenant.community().as_uuid()).bind(&owner).execute(&f.pool).await.unwrap();
        let auth = crate::handlers::ingest::IngestAuth::Http {
            pubkey: f.owner.public_key(),
            scopes: vec![buzz_auth::Scope::ReposWrite],
            auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
            issuer: None,
        };
        let labels_id: buzz_core::governance::DocumentId =
            format!("labels:{repo}").parse().unwrap();
        for (document, body) in [
            (
                "floor".parse().unwrap(),
                r#"{"version":1,"body":{"type":"floor","rules":[{"id":"high-review","refs":["refs/heads/main"],"labels":{"tier":"high"},"require":[{"type":"review","count":1,"group":null}]}],"labels":{"tier":{"values":["high","low"],"default":"low"}},"max_grant_seconds":3600}}"#,
            ),
            (
                labels_id.clone(),
                r#"{"version":1,"body":{"type":"labels","values":{"tier":"high"}}}"#,
            ),
        ] {
            let event = command_builder(
                *f.tenant.community().as_uuid(),
                &document,
                &ExpectedHead::Absent,
                body,
            )
            .unwrap()
            .sign_with_keys(&f.owner)
            .unwrap();
            crate::handlers::ingest::ingest_event(&f.state, &f.tenant, event, auth.clone())
                .await
                .unwrap();
        }
        // Reconcile the legacy fixture manifest before attempting a governed land.
        let _ = f.snapshot().await;
        let options = super::super::super::hydrate::HydrationOptions {
            pack_cache: &f.state.git_pack_cache,
            scratch_dir: f.scratch.path(),
            max_pack_bytes: 1024 * 1024,
            max_repo_bytes: 2 * 1024 * 1024,
        };
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &owner,
            &f.repo,
            options,
        )
        .await
        .unwrap();
        let base = git(push.path(), &["rev-parse", "refs/heads/main"]).await;
        let base = base.trim().to_string();
        let tip = git(
            push.path(),
            &[
                "-c",
                "user.name=land",
                "-c",
                "user.email=land@example.invalid",
                "commit-tree",
                "refs/heads/main^{tree}",
                "-p",
                &base,
                "-m",
                "governed",
            ],
        )
        .await;
        let tip = tip.trim().to_string();
        git(push.path(), &["update-ref", "refs/heads/main", &tip]).await;

        assert!(
            matches!(f.land_push(&push, &parent).await, Verdict::Refused(_)),
            "protected high label requires review"
        );
        let edit = EventBuilder::new(Kind::Custom(9002), "")
            .tags([
                Tag::parse(["h", &f.channel.to_string()]).unwrap(),
                Tag::parse(["t", "tier:low"]).unwrap(),
            ])
            .sign_with_keys(&f.owner)
            .unwrap();
        let edit_auth = crate::handlers::ingest::IngestAuth::Http {
            pubkey: f.owner.public_key(),
            scopes: vec![
                buzz_auth::Scope::ChannelsWrite,
                buzz_auth::Scope::AdminChannels,
            ],
            auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
            issuer: None,
        };
        crate::handlers::ingest::ingest_event(&f.state, &f.tenant, edit, edit_auth)
            .await
            .unwrap();
        assert!(
            matches!(f.land_push(&push, &parent).await, Verdict::Refused(_)),
            "channel metadata must not weaken the land rule"
        );
        let head = f
            .state
            .db
            .governance_head(
                f.tenant.community(),
                &labels_id,
                f.owner.public_key().as_bytes(),
                !f.state.config.require_relay_membership,
            )
            .await
            .unwrap()
            .unwrap();
        let labels = command_builder(
            *f.tenant.community().as_uuid(),
            &labels_id,
            &ExpectedHead::Event(head.id.to_hex()),
            r#"{"version":1,"body":{"type":"labels","values":{"tier":"low"}}}"#,
        )
        .unwrap()
        .sign_with_keys(&f.owner)
        .unwrap();
        crate::handlers::ingest::ingest_event(&f.state, &f.tenant, labels, auth)
            .await
            .unwrap();
        assert_eq!(
            f.land_push(&push, &parent).await,
            Verdict::Landed,
            "a governed label change can alter the decision"
        );
    }

    /// NIP-IA archival is visibility, not access (NIP-IA.md:436): an archived
    /// identity's push lands.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn an_archived_identity_push_lands() {
        let f = Fixture::new().await;
        let owner = f.owner.public_key().to_hex();
        assert!(f
            .state
            .db
            .archive(
                Scope::Home(f.tenant.community()),
                &owner,
                "self",
                &owner,
                None,
                None,
                &"c".repeat(64)
            )
            .await
            .unwrap());
        let before = f.snapshot().await.digest;
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &owner,
            &f.repo,
            super::super::super::hydrate::HydrationOptions {
                pack_cache: &f.state.git_pack_cache,
                scratch_dir: f.scratch.path(),
                max_pack_bytes: 1024 * 1024,
                max_repo_bytes: 2 * 1024 * 1024,
            },
        )
        .await
        .unwrap();
        git(
            push.path(),
            &["update-ref", "refs/heads/archived", "refs/heads/main"],
        )
        .await;
        assert_eq!(
            f.land_push(&push, &parent).await,
            super::super::super::land::Verdict::Landed
        );
        assert_ne!(f.snapshot().await.digest, before);
    }

    /// As a relay that predates the land pushes: hydrate the pointer, add
    /// `branch`, publish by the pointer CAS alone. The row does not move.
    async fn legacy_publish(
        f: &Fixture,
        branch: &str,
    ) -> (super::super::super::manifest::Manifest, String) {
        let owner = f.owner.public_key().to_hex();
        let scratch = f.scratch.path().join(branch);
        std::fs::create_dir(&scratch).unwrap();
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &owner,
            &f.repo,
            super::super::super::hydrate::HydrationOptions {
                pack_cache: &f.state.git_pack_cache,
                scratch_dir: &scratch,
                max_pack_bytes: 1024 * 1024,
                max_repo_bytes: 2 * 1024 * 1024,
            },
        )
        .await
        .unwrap();
        git(
            push.path(),
            &[
                "update-ref",
                &format!("refs/heads/{branch}"),
                "refs/heads/main",
            ],
        )
        .await;
        let published = super::super::super::cas_publish::cas_publish(
            &f.state.git_store,
            &f.tenant,
            push.path(),
            &owner,
            &f.repo,
            &parent,
            &super::super::super::cas_publish::snapshot_workspace(push.path())
                .await
                .unwrap(),
            limits(push.hydrated_bytes()),
        )
        .await
        .unwrap();
        let digest = published.manifest_key.strip_prefix("manifests/").unwrap();
        (published.manifest, digest.to_owned())
    }

    /// Mixed-version rollout: a relay without the land publishes by the
    /// pointer CAS alone, moving the cache m0 -> m1 (parent m0) while the
    /// row stays at m0. An ungoverned repository adopts m1, because it was
    /// built directly on the row: reads serve it and writes build on it. A
    /// governed one refuses writes with 409 and reads serve the row, hiding
    /// m1, until an operator reconciles it. So does an ungoverned one whose
    /// cache forked from an older state; a chain of legacy pushes on the
    /// row is adopted whole.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_legacy_pointer_publish_is_adopted_only_when_ungoverned_and_built_on_the_row() {
        use super::super::super::land::{committed_for_read, committed_for_write, coordinate};
        for governed in [false, true] {
            let f = Fixture::new().await;
            if governed {
                f.floor().await;
            }
            let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
            let row = || async {
                f.state
                    .db
                    .git_repo_manifest(f.tenant.community(), &repo)
                    .await
                    .unwrap()
            };
            // A read seeds the row from the cache: row = cache = m0.
            let m0 = f.snapshot().await;
            assert_eq!(row().await.as_deref(), Some(m0.digest.as_str()));
            let (m1, d1) = legacy_publish(&f, "legacy-push").await;
            assert_eq!(m1.parent.as_deref(), Some(m0.digest.as_str()));
            assert_eq!(row().await.as_deref(), Some(m0.digest.as_str()));
            if governed {
                let refused = committed_for_write(&f.state, &f.tenant, &repo)
                    .await
                    .map(|_| ())
                    .expect_err("a legacy publish refuses governed writes");
                assert_eq!(refused.status(), StatusCode::CONFLICT);
                assert_eq!(
                    f.call(
                        &f.owner,
                        Some(json!({"branch": "main", "expected_manifest": m0.digest})),
                        None
                    )
                    .await
                    .0,
                    StatusCode::CONFLICT,
                    "the owner's governed write through the route refuses too"
                );
                let read = committed_for_read(&f.state, &f.tenant, &repo)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    read,
                    (m0.digest.clone(), m0.manifest.clone()),
                    "governed reads serve the row"
                );
                assert_eq!(row().await.as_deref(), Some(m0.digest.as_str()));
                continue;
            }
            // Each door adopts on its own: a write adopts m1, a read adopts
            // m2 (parent m1).
            let (_, digest, _) = committed_for_write(&f.state, &f.tenant, &repo)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(digest, d1, "writes build on the adopted push");
            assert_eq!(row().await.as_deref(), Some(d1.as_str()));
            let (_, d2) = legacy_publish(&f, "second").await;
            let read = committed_for_read(&f.state, &f.tenant, &repo)
                .await
                .unwrap()
                .unwrap();
            assert!(read.1.refs.contains_key("refs/heads/second"), "reads adopt");
            assert_eq!(read.0, d2, "a read names the manifest it serves");
            assert_eq!(row().await.as_deref(), Some(d2.as_str()));
            // Two legacy pushes past the row: the chain from the cache reaches
            // the row, so both are adopted.
            let (_, d3) = legacy_publish(&f, "third").await;
            let (m4, d4) = legacy_publish(&f, "fourth").await;
            assert_eq!(m4.parent.as_deref(), Some(d3.as_str()));
            let (_, digest, _) = committed_for_write(&f.state, &f.tenant, &repo)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(digest, d4, "a chain of legacy pushes is adopted");
            assert_eq!(row().await.as_deref(), Some(d4.as_str()));
            // A legacy push that forked from an older state is not built on
            // the row, so nothing is adopted.
            let mut fork = m4.clone();
            fork.parent = Some(d2.clone());
            fork.published_at = Some(m4.published_at.unwrap_or(0) + 1);
            let key = f
                .state
                .git_store
                .put_manifest(&fork.canonical_bytes().unwrap())
                .await
                .unwrap();
            let pointer = super::super::super::manifest::pointer_key(
                f.tenant.community(),
                &repo.owner,
                &repo.name,
            );
            let (etag, _) = f
                .state
                .git_store
                .get_pointer(&pointer)
                .await
                .unwrap()
                .unwrap();
            f.state
                .git_store
                .put_pointer(
                    &pointer,
                    key.strip_prefix("manifests/").unwrap().as_bytes(),
                    super::super::super::store::Precond::IfMatch(etag),
                )
                .await
                .unwrap();
            assert_eq!(
                committed_for_write(&f.state, &f.tenant, &repo)
                    .await
                    .map(|_| ())
                    .expect_err("a forked legacy publish refuses")
                    .status(),
                StatusCode::CONFLICT
            );
            assert_eq!(row().await.as_deref(), Some(d4.as_str()));
        }
    }

    /// Governance turned on over a pending legacy push (`governUnreconciled`
    /// in `GitCache.qnt`): the cache is m1 on the row's m0. Once governed,
    /// adoption is refused and m1 doesn't trail m0, so every later write
    /// would refuse with 409. The first floor, or a repository's first
    /// rules, adopts m1 before it applies; writes then build on m1.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn governing_adopts_a_pending_legacy_push_first() {
        use super::super::super::land::{committed_for_write, coordinate};
        for document in ["floor", "rules"] {
            let f = Fixture::new().await;
            let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
            let m0 = f.snapshot().await;
            let (_, d1) = legacy_publish(&f, "legacy-push").await;
            let row = f
                .state
                .db
                .git_repo_manifest(f.tenant.community(), &repo)
                .await
                .unwrap();
            assert_eq!(row.as_deref(), Some(m0.digest.as_str()), "{document}");
            if document == "floor" {
                f.floor().await;
            } else {
                f.govern(
                    &f.owner,
                    &format!("rules:{repo}"),
                    &buzz_core::governance::ExpectedHead::Absent,
                    r#"{"version":1,"body":{"type":"rules","rules":[]}}"#,
                )
                .await;
            }
            let write = committed_for_write(&f.state, &f.tenant, &repo)
                .await
                .map(|loaded| loaded.map(|(_, digest, _)| digest))
                .map_err(|refused| refused.status());
            assert_eq!(
                write,
                Ok(Some(d1)),
                "{document}: writes build on the legacy push"
            );
        }
    }

    /// Sign `body` for `document` as `signer` and ingest it as `govern`
    /// does, returning the command and the outcome.
    async fn try_govern(
        f: &Fixture,
        signer: &Keys,
        document: &str,
        body: &str,
    ) -> (
        nostr::Event,
        Result<(), crate::handlers::ingest::IngestError>,
    ) {
        let event = buzz_core::governance::command_builder(
            *f.tenant.community().as_uuid(),
            &document.parse().unwrap(),
            &buzz_core::governance::ExpectedHead::Absent,
            body,
        )
        .unwrap()
        .sign_with_keys(signer)
        .unwrap();
        (event.clone(), ingest_command(f, signer, event).await)
    }

    async fn ingest_command(
        f: &Fixture,
        signer: &Keys,
        event: nostr::Event,
    ) -> Result<(), crate::handlers::ingest::IngestError> {
        let auth = crate::handlers::ingest::IngestAuth::Http {
            pubkey: signer.public_key(),
            scopes: vec![buzz_auth::Scope::ReposWrite],
            auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
            issuer: None,
        };
        crate::handlers::ingest::ingest_event(&f.state, &f.tenant, event, auth)
            .await
            .map(|_| ())
    }

    const EMPTY_FLOOR: &str =
        r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{},"max_grant_seconds":3600}}"#;
    const EMPTY_RULES: &str = r#"{"version":1,"body":{"type":"rules","rules":[]}}"#;

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_fresh_floor_can_finish_after_its_repository_sweep() {
        use crate::handlers::ingest::IngestError;
        use buzz_core::governance::{command_builder, DocumentId, ExpectedHead};

        let f = Fixture::new().await;
        let community = f.tenant.community();
        sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'admin') ON CONFLICT (community_id,pubkey) DO UPDATE SET role='admin'")
            .bind(community.as_uuid())
            .bind(f.owner.public_key().to_hex())
            .execute(&f.pool)
            .await
            .unwrap();
        let old_tip = f.snapshot().await.digest;
        let (_, pending_tip) = legacy_publish(&f, "pending-floor-adoption").await;
        let database_clock = || {
            sqlx::query_scalar::<_, i64>(
                "SELECT floor(extract(epoch FROM clock_timestamp()))::bigint",
            )
            .fetch_one(&f.pool)
        };
        let floor = |seconds: i64| {
            command_builder(
                *community.as_uuid(),
                &DocumentId::Floor,
                &ExpectedHead::Absent,
                EMPTY_FLOOR,
            )
            .unwrap()
            .custom_created_at(nostr::Timestamp::from(u64::try_from(seconds).unwrap()))
            .sign_with_keys(&f.owner)
            .unwrap()
        };

        let stale =
            ingest_command(&f, &f.owner, floor(database_clock().await.unwrap() - 121)).await;
        assert!(
            matches!(stale, Err(IngestError::Rejected(ref message)) if message.contains("stale governance command")),
            "{stale:?}"
        );
        assert_eq!(row(&f).await.as_deref(), Some(old_tip.as_str()));

        let signed_at = database_clock().await.unwrap() - 110;
        let event = floor(signed_at);
        let command_id = event.id.to_hex();
        let (arrived, release) =
            crate::nip_fi_test_hooks::git_governance_sweep_hook::arm(community);
        let send = ingest_command(&f, &f.owner, event);
        let wait_out_window = async {
            tokio::time::timeout(std::time::Duration::from_secs(8), arrived)
                .await
                .expect("fresh floor reached the sweep")
                .unwrap();
            sqlx::query(
                "SELECT pg_sleep(GREATEST(0, $1::bigint - extract(epoch FROM clock_timestamp())))",
            )
            .bind(signed_at + 121)
            .execute(&f.pool)
            .await
            .unwrap();
            release.notify_one();
        };
        let (result, ()) = tokio::join!(send, wait_out_window);
        assert!(
            result.is_ok(),
            "a floor admitted before its sweep can finish: {result:?}"
        );
        assert_eq!(row(&f).await.as_deref(), Some(pending_tip.as_str()));
        let recorded: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM audit_log WHERE community_id=$1 \
             AND action='governance_changed' AND object_id=$2)",
        )
        .bind(community.as_uuid())
        .bind(command_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert!(recorded, "the admitted floor committed");
    }

    /// The enable's sweep follows the command's own checks: a command that
    /// will be refused moves no row, and an accepted command's replay reads
    /// no object, so it succeeds with the store down.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_refused_or_replayed_enable_touches_no_repository() {
        use super::super::super::land::coordinate;
        let mut f = Fixture::new().await;
        let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let m0 = f.snapshot().await.digest;
        let (_, d1) = legacy_publish(&f, "legacy-push").await;
        assert_eq!(row(&f).await.as_deref(), Some(m0.as_str()));
        // An agent on the roster as a relay admin whose owner is not one:
        // the roster says admin, `authorize` says no.
        let agent = Keys::generate();
        sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'admin')")
            .bind(f.tenant.community().as_uuid())
            .bind(agent.public_key().to_hex())
            .execute(&f.pool)
            .await
            .unwrap();
        f.state
            .db
            .ensure_user(
                Scope::Home(f.tenant.community()),
                agent.public_key().as_bytes(),
            )
            .await
            .unwrap();
        sqlx::query("UPDATE users SET agent_owner_pubkey=$3 WHERE community_id=$1 AND pubkey=$2")
            .bind(f.tenant.community().as_uuid())
            .bind(agent.public_key().to_bytes().to_vec())
            .bind(f.maintainer.public_key().to_bytes().to_vec())
            .execute(&f.pool)
            .await
            .unwrap();
        let stranger = Keys::generate();
        let rules = format!("rules:{repo}");
        for (who, signer, document, body) in [
            ("an admin agent's floor", &agent, "floor", EMPTY_FLOOR),
            ("a stranger's rules", &stranger, rules.as_str(), EMPTY_RULES),
        ] {
            let (_, outcome) = try_govern(&f, signer, document, body).await;
            assert!(outcome.is_err(), "{who} is refused");
            assert_eq!(
                row(&f).await.as_deref(),
                Some(m0.as_str()),
                "{who}: a refused command moves no row"
            );
        }
        let (accepted, outcome) = try_govern(&f, &f.owner, &rules, EMPTY_RULES).await;
        outcome.unwrap();
        assert_eq!(row(&f).await.as_deref(), Some(d1.as_str()));
        let mut down = (*f.state).clone();
        down.git_store = super::super::super::store::GitStore::new(
            "http://127.0.0.1:9",
            "buzz_dev",
            "buzz_dev_secret",
            "buzz-git",
            "us-east-1",
            buzz_media::config::S3AddressingStyle::Path,
        )
        .unwrap();
        f.state = Arc::new(down);
        let owner = f.owner.clone();
        assert!(
            ingest_command(&f, &owner, accepted).await.is_ok(),
            "an accepted command's replay reads no object"
        );
    }

    /// A sweep that cannot finish its check refuses the command and changes
    /// nothing, and the same enable succeeds once the check can finish.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn an_enable_whose_sweep_fails_is_refused_until_it_can_check() {
        use super::super::super::land::{committed_for_write, coordinate};
        let f = Fixture::new().await;
        let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let m0 = f.snapshot().await.digest;
        let (_, d1) = legacy_publish(&f, "legacy-one").await;
        let (_, d2) = legacy_publish(&f, "legacy-two").await;
        // The chain m0 <- d1 <- d2 can't be walked without d1's manifest.
        let key = format!("manifests/{d1}");
        let bytes = f.state.git_store.get(&key).await.unwrap();
        let bucket = s3::Bucket::new(
            &std::env::var("BUZZ_TEST_S3_BUCKET").unwrap_or_else(|_| "buzz-git".into()),
            s3::Region::Custom {
                region: "us-east-1".into(),
                endpoint: std::env::var("BUZZ_TEST_S3_ENDPOINT").unwrap(),
            },
            s3::creds::Credentials::new(
                Some("buzz_dev"),
                Some("buzz_dev_secret"),
                None,
                None,
                None,
            )
            .unwrap(),
        )
        .unwrap()
        .with_path_style();
        bucket.delete_object(&key).await.unwrap();
        let admin = f.owner.public_key().to_hex();
        sqlx::query("INSERT INTO relay_members (community_id,pubkey,role) VALUES ($1,$2,'admin') ON CONFLICT (community_id,pubkey) DO UPDATE SET role='admin'")
            .bind(f.tenant.community().as_uuid()).bind(&admin).execute(&f.pool).await.unwrap();
        let (_, refused) = try_govern(&f, &f.owner, "floor", EMPTY_FLOOR).await;
        let reason = format!("{refused:?}");
        assert!(
            refused.is_err() && reason.contains(&repo.to_string()),
            "a failed check refuses the enable and names the repository: {reason}"
        );
        assert_eq!(row(&f).await.as_deref(), Some(m0.as_str()));
        f.state.git_store.put_manifest(&bytes).await.unwrap();
        let (_, retried) = try_govern(&f, &f.owner, "floor", EMPTY_FLOOR).await;
        retried.unwrap();
        let write = committed_for_write(&f.state, &f.tenant, &repo)
            .await
            .map(|loaded| loaded.map(|(_, digest, _)| digest))
            .map_err(|refused| refused.status());
        assert_eq!(write, Ok(Some(d2)), "the retried enable adopted the chain");
    }

    /// Governance pins the legacy tip even when a repository has never landed.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn governance_enable_pins_the_existing_manifest_before_the_first_load() {
        use super::super::super::land::{committed_for_write, coordinate};
        for document in ["floor", "rules"] {
            let f = Fixture::new().await;
            let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
            let (_, d1) = legacy_publish(&f, "legacy-one").await;
            let (m2, d2) = legacy_publish(&f, "legacy-two").await;
            assert_eq!(m2.parent.as_deref(), Some(d1.as_str()), "{document}");
            assert_eq!(row(&f).await, None, "{document}: nothing has landed");
            if document == "floor" {
                let empty = coordinate(&repo.owner, "empty-reservation");
                f.state
                    .db
                    .reserve_repo_name(Scope::Home(f.tenant.community()), &empty.name, &empty.owner)
                    .await
                    .unwrap();
                f.floor().await;
                assert!(
                    super::super::super::land::committed_for_read(&f.state, &f.tenant, &empty)
                        .await
                        .unwrap()
                        .is_none()
                );
                for pin in [false, true] {
                    let candidate = f
                        .state
                        .db
                        .git_repo_bootstrap_manifest(f.tenant.community(), &empty, &d2, false, pin)
                        .await
                        .unwrap();
                    assert_eq!(candidate, None, "only the announcement seed is eligible");
                }
                let released = f
                    .state
                    .db
                    .release_repo_name(Scope::Home(f.tenant.community()), &empty.name, &empty.owner)
                    .await
                    .unwrap();
                assert_eq!(
                    released, 1,
                    "an incomplete announcement can release its name"
                );
            } else {
                f.govern(
                    &f.owner,
                    &format!("rules:{repo}"),
                    &buzz_core::governance::ExpectedHead::Absent,
                    r#"{"version":1,"body":{"type":"rules","rules":[]}}"#,
                )
                .await;
            }
            assert_eq!(
                row(&f).await.as_ref(),
                Some(&d2),
                "{document}: enable pins the current manifest"
            );
            let write = committed_for_write(&f.state, &f.tenant, &repo)
                .await
                .map(|loaded| loaded.map(|(_, digest, _)| digest))
                .map_err(|refused| refused.status());
            assert_eq!(
                write,
                Ok(Some(d2)),
                "{document}: the first governed load builds on the chain"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn governed_first_load_accepts_the_announcement_seed() {
        use super::super::super::land::{committed_for_read, committed_for_write, coordinate};
        let mut f = Fixture::new().await;
        let event = announce_fresh(&mut f, nostr::Timestamp::now());
        let announced = store_announcement(&f, &event).await;
        assert!(announced.reserved);
        f.floor().await;
        crate::handlers::side_effects::seed_repo_announcement(
            &f.tenant,
            &event,
            &f.state,
            (&announced).into(),
            &Default::default(),
        )
        .await
        .unwrap();
        let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let (digest, manifest) = committed_for_read(&f.state, &f.tenant, &repo)
            .await
            .unwrap()
            .expect("read the announcement");
        assert!(manifest.is_seed());
        assert_eq!(row(&f).await, None);
        let (_, written, _) = committed_for_write(&f.state, &f.tenant, &repo)
            .await
            .unwrap()
            .expect("pin the announcement");
        assert_eq!(written, digest);
        assert_eq!(row(&f).await, Some(digest));
    }

    // Cache recovery and legacy adoption

    /// Hydrate `loaded` as receive-pack does into a fresh scratch dir named
    /// `dir`, and point `branch` at a new commit on top of `main` (or on
    /// nothing, for an empty repository).
    async fn hydrate_with_commit(
        f: &Fixture,
        loaded: Option<(
            Option<super::super::super::store::ETag>,
            String,
            super::super::super::manifest::Manifest,
        )>,
        dir: &str,
        branch: &str,
    ) -> (
        super::super::super::hydrate::HydratedRepo,
        super::super::super::cas_publish::ParentState,
    ) {
        let scratch = f.scratch.path().join(dir);
        std::fs::create_dir(&scratch).unwrap();
        let (push, parent) = super::super::super::hydrate::hydrate_loaded_for_write(
            &f.state.git_store,
            loaded,
            super::super::super::hydrate::HydrationOptions {
                pack_cache: &f.state.git_pack_cache,
                scratch_dir: &scratch,
                max_pack_bytes: 1024 * 1024,
                max_repo_bytes: 2 * 1024 * 1024,
            },
        )
        .await
        .unwrap();
        // A commit of its own: one file named for `branch`, on `main` if any.
        let work = scratch.join("work");
        std::fs::create_dir(&work).unwrap();
        std::fs::write(work.join(format!("{branch}.txt")), branch).unwrap();
        let wt = format!("--work-tree={}", work.display());
        if parent.parent.refs.contains_key("refs/heads/main") {
            git(push.path(), &[&wt, "read-tree", "refs/heads/main"]).await;
        }
        git(push.path(), &[&wt, "add", "-A"]).await;
        let tree = git(push.path(), &[&wt, "write-tree"]).await;
        let mut args = vec![
            "-c",
            "user.name=Cache Test",
            "-c",
            "user.email=cache-test@example.invalid",
            "commit-tree",
            tree.trim(),
            "-m",
            branch,
        ];
        if parent.parent.refs.contains_key("refs/heads/main") {
            args.extend(["-p", "refs/heads/main"]);
        }
        let commit = git(push.path(), &args).await;
        git(
            push.path(),
            &["update-ref", &format!("refs/heads/{branch}"), commit.trim()],
        )
        .await;
        (push, parent)
    }

    /// The next push as receive-pack makes it: load the committed state
    /// (`transport.rs:1537`), hydrate it, add `branch`, land. `Err` is the
    /// status the load refused with.
    async fn next_push(
        f: &Fixture,
        branch: &str,
    ) -> Result<super::super::super::land::Verdict, StatusCode> {
        let repo = super::super::super::land::coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let loaded = super::super::super::land::committed_for_write(&f.state, &f.tenant, &repo)
            .await
            .map_err(|r| r.status())?;
        let (push, parent) =
            hydrate_with_commit(f, loaded, &format!("next-{branch}"), branch).await;
        Ok(f.land_push(&push, &parent).await)
    }

    /// The pointer's version and body.
    async fn pointer_now(f: &Fixture) -> Option<(String, String)> {
        let key = super::super::super::manifest::pointer_key(
            f.tenant.community(),
            &f.owner.public_key().to_hex(),
            &f.repo,
        );
        f.state
            .git_store
            .get_pointer(&key)
            .await
            .unwrap()
            .map(|(etag, body)| (etag.0, String::from_utf8(body.to_vec()).unwrap()))
    }

    async fn manifest_at(f: &Fixture, digest: &str) -> super::super::super::manifest::Manifest {
        super::super::super::manifest::Manifest::from_bytes(
            &f.state
                .git_store
                .get(&format!("manifests/{digest}"))
                .await
                .unwrap(),
        )
        .unwrap()
    }

    /// A repository that had no pointer when governance applied, and then
    /// gained one from a relay that predates the land, is not served from
    /// that pointer: with no committed manifest, a governed door accepts only
    /// the announcement seed.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn governed_doors_refuse_a_late_pointer_with_no_committed_manifest() {
        use super::super::super::land::{committed_for_read, committed_for_write, coordinate};
        let mut f = Fixture::new().await;
        let event = announce_fresh(&mut f, nostr::Timestamp::now());
        assert!(store_announcement(&f, &event).await.reserved);
        f.floor().await;
        let source = f.scratch.path().join("late");
        std::fs::create_dir(&source).unwrap();
        git(&source, &["init", "--initial-branch=main"]).await;
        git(&source, &["config", "user.name", "Git settings test"]).await;
        git(
            &source,
            &["config", "user.email", "git-settings@example.invalid"],
        )
        .await;
        git(&source, &["commit", "--allow-empty", "-m", "late"]).await;
        super::super::super::cas_publish::cas_publish(
            &f.state.git_store,
            &f.tenant,
            &source,
            &f.owner.public_key().to_hex(),
            &f.repo,
            &super::super::super::cas_publish::ParentState::fresh(),
            &super::super::super::cas_publish::snapshot_workspace(&source)
                .await
                .unwrap(),
            limits(0),
        )
        .await
        .unwrap();
        let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let read = committed_for_read(&f.state, &f.tenant, &repo)
            .await
            .map(|loaded| loaded.map(|(digest, _)| digest))
            .map_err(|response| response.status());
        assert_eq!(read, Err(StatusCode::CONFLICT), "read");
        let write = committed_for_write(&f.state, &f.tenant, &repo)
            .await
            .map(|loaded| loaded.map(|(_, digest, _)| digest))
            .map_err(|response| response.status());
        assert_eq!(write, Err(StatusCode::CONFLICT), "write");
        assert_eq!(row(&f).await, None, "nothing pinned the late pointer");
    }

    async fn row(f: &Fixture) -> Option<String> {
        f.state
            .db
            .git_repo_manifest(
                f.tenant.community(),
                &super::super::super::land::coordinate(&f.owner.public_key().to_hex(), &f.repo),
            )
            .await
            .unwrap()
    }

    /// Point `f` at a fresh repository `f.owner` announces in `f.channel`,
    /// stored as ingest stores it (the reservation commits, no pointer yet).
    fn announce_fresh(f: &mut Fixture, at: nostr::Timestamp) -> nostr::Event {
        f.repo = format!("repo-{}", uuid::Uuid::new_v4().simple());
        announcement_of(f, at)
    }

    fn announcement_of(f: &Fixture, at: nostr::Timestamp) -> nostr::Event {
        EventBuilder::new(Kind::Custom(30617), "")
            .tags([
                Tag::parse(["d", &f.repo]).unwrap(),
                Tag::parse(["buzz-channel", &f.channel.to_string()]).unwrap(),
            ])
            .custom_created_at(at)
            .sign_with_keys(&f.owner)
            .unwrap()
    }

    async fn store_announcement(f: &Fixture, event: &nostr::Event) -> buzz_db::git_repo::Announced {
        f.state
            .db
            .store_git_repo_announcement(
                f.tenant.community(),
                event,
                &f.repo,
                Some(f.channel),
                10,
                crate::handlers::side_effects::initial_ref_state(
                    &f.state,
                    &f.tenant,
                    &event.pubkey,
                    &f.repo,
                ),
            )
            .await
            .unwrap()
    }

    /// What the owner sees after the race: the next push, the default-branch
    /// GET, and the default-branch set.
    async fn writable(
        f: &Fixture,
    ) -> (
        Result<super::super::super::land::Verdict, StatusCode>,
        StatusCode,
        StatusCode,
    ) {
        let get = f.call(&f.owner, None, None).await.0;
        let digest = row(f).await.unwrap_or_default();
        let set = f
            .call(
                &f.owner,
                Some(json!({"branch": "main", "expected_manifest": digest})),
                None,
            )
            .await
            .0;
        let push = next_push(f, "after").await;
        (push, get, set)
    }

    /// 1. A first push loads the committed state while its announcement is
    /// between commit and pointer seed: no cache, no row manifest. It lands
    /// M1 (parent `None`); then the seed's create-only PUT beats the land's
    /// cache write. The repository must stay writable.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn seed_wins_after_a_fresh_push() {
        use super::super::super::land::{committed_for_write, coordinate, write_cache, Verdict};
        let mut f = Fixture::new().await;
        let event = announce_fresh(&mut f, nostr::Timestamp::now());
        let announced = store_announcement(&f, &event).await;
        assert!(announced.inserted && announced.reserved);
        let gate = Arc::new(crate::handlers::side_effects::GitRepoAnnouncementGate::default());
        let seeding = {
            let (state, tenant, gate) = (f.state.clone(), f.tenant.clone(), gate.clone());
            tokio::spawn(async move {
                crate::handlers::side_effects::seed_repo_announcement(
                    &tenant,
                    &event,
                    &state,
                    (&announced).into(),
                    &crate::handlers::side_effects::GitRepoAnnouncementHooks {
                        post_lease_gate: Some(gate),
                    },
                )
                .await
            })
        };
        gate.reached.notified().await;
        let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let loaded = committed_for_write(&f.state, &f.tenant, &repo)
            .await
            .unwrap();
        assert!(loaded.is_none(), "no cache and no row manifest yet");
        let (push, parent) = hydrate_with_commit(&f, loaded, "first", "main").await;
        let (verdict, m1) = f
            .land_push_with(&f.owner, &push, &parent, None, false)
            .await;
        assert_eq!(verdict, Verdict::Landed);
        assert_eq!(manifest_at(&f, &m1).await.parent, None);
        // The seed wins the pointer, then the land's cache write loses.
        gate.resume.notify_one();
        seeding.await.unwrap().unwrap();
        let serving_write =
            buzz_deletion::acquire_serving_write(&f.state.db, f.tenant.community(), "git_test")
                .await
                .unwrap();
        let written = write_cache(
            &serving_write,
            &f.state.git_store,
            &f.tenant,
            &repo,
            None,
            &m1,
        )
        .await;
        assert!(
            written.is_none(),
            "the land's create-only cache write loses"
        );
        serving_write.finish().await.unwrap();
        let (_, cached) = pointer_now(&f).await.expect("the seed wrote the pointer");
        let seed = manifest_at(&f, &cached).await;
        assert!(
            cached != m1 && seed.parent.is_none() && seed.refs.is_empty(),
            "the regime: cache is the empty seed, row is M1"
        );
        assert_eq!(row(&f).await.as_deref(), Some(m1.as_str()));
        assert_eq!(
            writable(&f).await,
            (Ok(Verdict::Landed), StatusCode::OK, StatusCode::OK),
            "(next push, default-branch GET, default-branch set) after the seed won"
        );
    }

    /// 2. A first land commits row M1 but its cache write fails, so no
    /// pointer exists. A same-owner re-announce then seeds the empty pointer
    /// E through `ensure_manifest_pointer`. The next push must land.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn reannounce_after_a_lost_cache_write() {
        use super::super::super::land::Verdict;
        let mut f = Fixture::new().await;
        let now = nostr::Timestamp::now().as_secs();
        let first = announce_fresh(&mut f, nostr::Timestamp::from(now - 10));
        // Reserved with no pointer, as when the announcement's seed has not run.
        let announced = store_announcement(&f, &first).await;
        assert!(announced.reserved);
        assert_eq!(pointer_now(&f).await, None);
        let (push, parent) = hydrate_with_commit(&f, None, "first", "main").await;
        let (verdict, m1) = f
            .land_push_with(&f.owner, &push, &parent, None, false)
            .await;
        assert_eq!(verdict, Verdict::Landed);
        assert_eq!(row(&f).await.as_deref(), Some(m1.as_str()));
        assert_eq!(pointer_now(&f).await, None, "the cache write was lost");
        // Same-owner re-announce: AlreadyOwned, so ensure_manifest_pointer.
        let again = announcement_of(&f, nostr::Timestamp::from(now));
        let reannounced = store_announcement(&f, &again).await;
        assert!(!reannounced.reserved);
        crate::handlers::side_effects::seed_repo_announcement(
            &f.tenant,
            &again,
            &f.state,
            (&reannounced).into(),
            &Default::default(),
        )
        .await
        .unwrap();
        let (_, cached) = pointer_now(&f).await.expect("the re-announce seeded");
        assert!(cached != m1 && manifest_at(&f, &cached).await.refs.is_empty());
        assert_eq!(
            next_push(&f, "after").await,
            Ok(Verdict::Landed),
            "the next push after the re-announce seeded E over row M1"
        );
    }

    /// 3. A relay that predates the land pushes twice (M2 on M1, M3 on M2)
    /// by the pointer alone while the row is at M1 and the repository is
    /// ungoverned. Reads must serve M3 and a push must land on it.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn legacy_push_two_hops() {
        use super::super::super::land::{committed_for_read, coordinate, Verdict};
        let f = Fixture::new().await;
        let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let m1 = f.snapshot().await.digest;
        assert_eq!(row(&f).await.as_deref(), Some(m1.as_str()));
        let (_, m2) = legacy_publish(&f, "legacy-two").await;
        let (m3_manifest, m3) = legacy_publish(&f, "legacy-three").await;
        assert_eq!(
            manifest_at(&f, &m2).await.parent.as_deref(),
            Some(m1.as_str())
        );
        assert_eq!(m3_manifest.parent.as_deref(), Some(m2.as_str()));
        assert_eq!(row(&f).await.as_deref(), Some(m1.as_str()));
        let read = committed_for_read(&f.state, &f.tenant, &repo)
            .await
            .map(|served| served.map(|(digest, _)| digest))
            .map_err(|r| r.status());
        let push = next_push(&f, "after").await;
        let landed_on = manifest_at(&f, &row(&f).await.unwrap()).await.parent;
        assert_eq!(
            (read, push, landed_on),
            (Ok(Some(m3.clone())), Ok(Verdict::Landed), Some(m3.clone())),
            "(read serves, next push, landed on) with M1 <- M2 <- M3 legacy on the pointer"
        );
    }

    /// 4. With the row one land ahead of the cache, neither door that holds
    /// no serving lease writes the pointer: the default-branch GET
    /// (`settings.rs:88`) and receive-pack before it takes its lease
    /// (`transport.rs:1537` vs `:2324`, driven by a request with no
    /// commands, which never takes one).
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn no_pointer_write_outside_a_lease() {
        use super::super::super::store::{CasOutcome, Precond};
        let f = Fixture::new().await;
        let owner = f.owner.public_key().to_hex();
        let pointer =
            super::super::super::manifest::pointer_key(f.tenant.community(), &owner, &f.repo);
        let a = f.snapshot().await;
        assert_eq!(f.set(&f.owner, "main", None).await.0, StatusCode::OK);
        let row_b = row(&f).await.unwrap();
        assert_ne!(a.digest, row_b);
        let rewind = || async {
            let (etag, _) = f
                .state
                .git_store
                .get_pointer(&pointer)
                .await
                .unwrap()
                .unwrap();
            let won = f
                .state
                .git_store
                .put_pointer(&pointer, a.digest.as_bytes(), Precond::IfMatch(etag))
                .await
                .unwrap();
            assert!(matches!(won, CasOutcome::Won(_)));
            pointer_now(&f).await
        };
        // The default-branch GET.
        let behind = rewind().await;
        let get = f.call(&f.owner, None, None).await.0;
        let after_get = pointer_now(&f).await;
        // receive-pack with no commands: authorized, loads, hydrates,
        // runs receive-pack, changes no ref, never takes its lease.
        let behind_rp = rewind().await;
        let repo_url = format!("http://{}/git/{owner}/{}", f.tenant.host(), f.repo);
        let request = Request::builder()
            .method("POST")
            .uri(format!("/git/{owner}/{}/git-receive-pack", f.repo))
            .header("host", f.tenant.host())
            .header("authorization", token(&f.owner, "GET", &repo_url, None))
            .header("content-type", "application/x-git-receive-pack-request")
            .body(Body::from("0000"))
            .unwrap();
        let rp = super::super::super::transport::git_router(f.state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status();
        let after_rp = pointer_now(&f).await;
        assert_eq!(
            (get, after_get == behind, rp, after_rp == behind_rp),
            (StatusCode::OK, true, StatusCode::OK, true),
            "(GET status, GET left the pointer, receive-pack status, receive-pack left the pointer)"
        );
    }

    /// 6. Only the exact announce-time seed trails the row. An empty
    /// parentless cache with another HEAD, or with a publish stamp, carries a
    /// choice the row lacks: a push is refused and the pointer is kept.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn only_the_exact_seed_trails() {
        use super::super::super::manifest::{pointer_key, Manifest};
        use super::super::super::store::{CasOutcome, Precond};
        let f = Fixture::new().await;
        let m1 = f.snapshot().await.digest;
        assert_eq!(
            row(&f).await.as_deref(),
            Some(m1.as_str()),
            "the row is at M1"
        );
        let key = pointer_key(
            f.tenant.community(),
            &f.owner.public_key().to_hex(),
            &f.repo,
        );
        let release = Manifest {
            head: "refs/heads/release".into(),
            ..Manifest::seed()
        };
        let stamped = Manifest {
            published_at: Some(1),
            ..Manifest::seed()
        };
        let mut outcomes = Vec::new();
        for (name, empty) in [("other-head", release), ("stamped", stamped)] {
            let stored = f
                .state
                .git_store
                .put_manifest(&empty.canonical_bytes().unwrap())
                .await
                .unwrap();
            let digest = stored.strip_prefix("manifests/").unwrap();
            let (etag, _) = f.state.git_store.get_pointer(&key).await.unwrap().unwrap();
            let won = f
                .state
                .git_store
                .put_pointer(&key, digest.as_bytes(), Precond::IfMatch(etag))
                .await
                .unwrap();
            assert!(matches!(won, CasOutcome::Won(_)), "{name}");
            let before = pointer_now(&f).await;
            let push = next_push(&f, name).await;
            outcomes.push((name, push, pointer_now(&f).await == before));
        }
        assert_eq!(
            outcomes,
            vec![
                ("other-head", Err(StatusCode::CONFLICT), true),
                ("stamped", Err(StatusCode::CONFLICT), true),
            ],
            "(cache, next push, pointer kept) for empty caches that are not the seed"
        );
    }

    /// 5. Two lands in a row lose their cache writes: the row is at M2
    /// (parent M1, parent M0) and the cache still at M0. A push must land.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn two_lost_cache_writes_in_a_row() {
        use super::super::super::land::Verdict;
        let f = Fixture::new().await;
        let m0 = f.snapshot().await;
        let cache = pointer_now(&f).await;
        let mut loaded = Some((m0.etag.clone(), m0.digest.clone(), m0.manifest.clone()));
        let mut chain = vec![m0.digest.clone()];
        for branch in ["lost-one", "lost-two"] {
            let (push, parent) = hydrate_with_commit(&f, loaded.take(), branch, branch).await;
            let (verdict, digest) = f
                .land_push_with(&f.owner, &push, &parent, None, false)
                .await;
            assert_eq!(verdict, Verdict::Landed, "{branch}");
            let manifest = manifest_at(&f, &digest).await;
            assert_eq!(manifest.parent.as_ref(), chain.last());
            loaded = Some((m0.etag.clone(), digest.clone(), manifest));
            chain.push(digest);
        }
        assert_eq!(row(&f).await.as_ref(), chain.last(), "row at M2");
        assert_eq!(pointer_now(&f).await, cache, "cache still at M0");
        assert_eq!(
            next_push(&f, "after").await,
            Ok(Verdict::Landed),
            "the next push with the row two lands ahead of the cache"
        );
    }

    /// Land `n` pushes from `m0` whose cache writes are all lost, each
    /// building on the last as its load would: the cache stays at `m0`.
    /// Returns the chain, `m0` first.
    async fn lose_cache_writes(f: &Fixture, m0: &DefaultBranchSnapshot, n: usize) -> Vec<String> {
        use super::super::super::land::Verdict;
        let mut loaded = Some((m0.etag.clone(), m0.digest.clone(), m0.manifest.clone()));
        let mut chain = vec![m0.digest.clone()];
        for i in 0..n {
            let branch = format!("lost-{i}");
            let (push, parent) = hydrate_with_commit(f, loaded.take(), &branch, &branch).await;
            let (verdict, digest) = f
                .land_push_with(&f.owner, &push, &parent, None, false)
                .await;
            assert_eq!(verdict, Verdict::Landed, "{branch}");
            let manifest = manifest_at(f, &digest).await;
            assert_eq!(manifest.parent.as_ref(), chain.last());
            loaded = Some((m0.etag.clone(), digest.clone(), manifest));
            chain.push(digest);
        }
        assert_eq!(
            row(f).await.as_ref(),
            chain.last(),
            "row at the chain's tip"
        );
        assert_eq!(
            pointer_now(f).await.map(|(_, digest)| digest).as_ref(),
            chain.first(),
            "cache still at M0"
        );
        chain
    }

    /// A cache `CHAIN_HOPS` lands behind the row is one lost cache write
    /// from stranding the repository. The next write's load advances it to
    /// the row under a serving lease first, so a land that loses its own
    /// cache write leaves it one land behind, and writes go on.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_cache_at_the_chain_bound_is_advanced_before_the_next_land() {
        use super::super::super::land::{committed_for_write, coordinate, Verdict, CHAIN_HOPS};
        let f = Fixture::new().await;
        let m0 = f.snapshot().await;
        let chain = lose_cache_writes(&f, &m0, CHAIN_HOPS).await;
        let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let loaded = committed_for_write(&f.state, &f.tenant, &repo)
            .await
            .map_err(|r| r.status())
            .expect("a cache at the bound loads")
            .expect("committed state");
        assert_eq!(Some(&loaded.1), chain.last(), "the load builds on the row");
        let (push, parent) = hydrate_with_commit(&f, Some(loaded), "at-bound", "at-bound").await;
        let (verdict, digest) = f
            .land_push_with(&f.owner, &push, &parent, None, false)
            .await;
        assert_eq!(verdict, Verdict::Landed);
        assert_eq!(
            row(&f).await,
            Some(digest),
            "a land past the bound, its cache write lost"
        );
        let cache = pointer_now(&f).await.map(|(_, digest)| digest);
        assert_eq!(
            next_push(&f, "after").await,
            Ok(Verdict::Landed),
            "the next push after a cache write lost at the bound"
        );
        assert_eq!(
            cache.as_ref(),
            chain.last(),
            "the load advanced the cache to the row before that land"
        );
    }

    /// A cache holding no state (the seed, or no pointer) trails every land,
    /// so a land's delayed cache write conditioned on it can win long after
    /// it committed. Once the row is [`CHAIN_HOPS`] deep, a write's load
    /// advances such a cache to the row, so that write loses and the
    /// repository stays writable. Mutation: count it as 0 behind -> the late
    /// write wins a cache past the bound and the next push gets a 409.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_late_seed_cache_write_cannot_strand_the_repository() {
        use super::super::super::manifest::{pointer_key, Manifest};
        use super::super::super::store::{CasOutcome, Precond};
        let f = Fixture::new().await;
        f.snapshot().await;
        let key = pointer_key(
            f.tenant.community(),
            &f.owner.public_key().to_hex(),
            &f.repo,
        );
        let stored = f
            .state
            .git_store
            .put_manifest(&Manifest::seed().canonical_bytes().unwrap())
            .await
            .unwrap();
        let seed = stored.strip_prefix("manifests/").unwrap();
        let (etag, _) = f.state.git_store.get_pointer(&key).await.unwrap().unwrap();
        let seeded = f
            .state
            .git_store
            .put_pointer(&key, seed.as_bytes(), Precond::IfMatch(etag))
            .await
            .unwrap();
        let CasOutcome::Won(seed) = seeded else {
            panic!("the cache is the seed");
        };
        assert_eq!(
            late_cache_write(&f, Precond::IfMatch(seed)).await,
            (false, Ok(super::super::super::land::Verdict::Landed)),
            "(the late seed-conditioned cache write won, the next push)"
        );
    }

    /// As above, for a repository whose pointer was never written: each
    /// land's cache write is create-only.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_late_create_only_cache_write_cannot_strand_the_repository() {
        use super::super::super::store::Precond;
        let mut f = Fixture::new().await;
        let event = announce_fresh(&mut f, nostr::Timestamp::now());
        assert!(store_announcement(&f, &event).await.reserved);
        assert_eq!(pointer_now(&f).await, None, "no pointer");
        assert_eq!(
            late_cache_write(&f, Precond::IfNoneMatchStar).await,
            (false, Ok(super::super::super::land::Verdict::Landed)),
            "(the late create-only cache write won, the next push)"
        );
    }

    /// Land `CHAIN_HOPS + 2` pushes through the write load, each losing its
    /// cache write, then let the first land's cache write arrive under
    /// `seen`: whether it won, and the next push.
    async fn late_cache_write(
        f: &Fixture,
        seen: super::super::super::store::Precond,
    ) -> (bool, Result<super::super::super::land::Verdict, StatusCode>) {
        use super::super::super::land::{committed_for_write, coordinate, Verdict, CHAIN_HOPS};
        let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let mut first = None;
        for i in 0..CHAIN_HOPS + 2 {
            let branch = format!("lost-{i}");
            let loaded = committed_for_write(&f.state, &f.tenant, &repo)
                .await
                .map_err(|r| r.status())
                .expect("each load");
            let (push, parent) = hydrate_with_commit(f, loaded, &branch, &branch).await;
            let (verdict, digest) = f
                .land_push_with(&f.owner, &push, &parent, None, false)
                .await;
            assert_eq!(verdict, Verdict::Landed, "{branch}");
            first.get_or_insert(digest);
        }
        let key = super::super::super::manifest::pointer_key(
            f.tenant.community(),
            &f.owner.public_key().to_hex(),
            &f.repo,
        );
        let late = f
            .state
            .git_store
            .put_pointer(&key, first.unwrap().as_bytes(), seen)
            .await
            .unwrap();
        (
            matches!(late, super::super::super::store::CasOutcome::Won(_)),
            next_push(f, "after").await,
        )
    }

    /// An advance that loses its CAS refuses the write with a retryable 503;
    /// the lost CAS writes nothing: the cache stays where the racing writer
    /// left it, within the bound, and the retry lands. Mutation: build on the
    /// stale ETag when the advance fails -> the load answers Ok.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_lost_cache_advance_refuses_the_write_and_the_retry_lands() {
        use super::super::super::land::{committed_for_write, coordinate, Verdict, CHAIN_HOPS};
        use super::super::super::store::{CasOutcome, Precond};
        use std::time::Duration;
        let f = Fixture::new().await;
        let m0 = f.snapshot().await;
        let chain = lose_cache_writes(&f, &m0, CHAIN_HOPS).await;
        let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
        let key = super::super::super::manifest::pointer_key(
            f.tenant.community(),
            &f.owner.public_key().to_hex(),
            &f.repo,
        );
        let (arrived, release) =
            crate::nip_fi_test_hooks::git_cache_advance_hook::arm(f.tenant.community());
        let race = async {
            tokio::time::timeout(Duration::from_secs(30), arrived)
                .await
                .expect("the load reached the advance")
                .unwrap();
            let (etag, _) = f.state.git_store.get_pointer(&key).await.unwrap().unwrap();
            let won = f
                .state
                .git_store
                .put_pointer(&key, chain[1].as_bytes(), Precond::IfMatch(etag))
                .await
                .unwrap();
            assert!(matches!(won, CasOutcome::Won(_)), "the racing cache write");
            release.notify_one();
        };
        let (loaded, ()) = tokio::join!(
            async {
                match committed_for_write(&f.state, &f.tenant, &repo).await {
                    Ok(_) => Ok(()),
                    Err(r) => {
                        let status = r.status();
                        let body = axum::body::to_bytes(r.into_body(), 1024).await.unwrap();
                        Err((status, String::from_utf8(body.to_vec()).unwrap()))
                    }
                }
            },
            race
        );
        assert_eq!(
            loaded,
            Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "repository cache could not be advanced; retry".to_owned()
            )),
            "the advance itself lost"
        );
        assert_eq!(
            pointer_now(&f).await.map(|(_, digest)| digest).as_ref(),
            Some(&chain[1]),
            "the cache stays within the bound"
        );
        assert_eq!(row(&f).await.as_ref(), chain.last(), "nothing landed");
        assert_eq!(next_push(&f, "retry").await, Ok(Verdict::Landed));
    }

    /// A cache already past the bound (an operator must reconcile it):
    /// the default-branch GET serves the row, as every read does, while
    /// pushes and the default-branch set still refuse with 409.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn the_default_branch_get_serves_the_row_past_the_chain_bound() {
        use super::super::super::land::CHAIN_HOPS;
        let f = Fixture::new().await;
        let m0 = f.snapshot().await;
        let chain = lose_cache_writes(&f, &m0, CHAIN_HOPS + 1).await;
        let (status, body) = f.call(&f.owner, None, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["manifest"].as_str(), chain.last().map(String::as_str));
        let tip = manifest_at(&f, chain.last().unwrap()).await;
        assert_eq!(
            body["head"].as_str(),
            Some(tip.head.as_str()),
            "the row's HEAD"
        );
        let (set, body) = f
            .call(
                &f.owner,
                Some(json!({"branch": "main", "expected_manifest": chain.last()})),
                None,
            )
            .await;
        assert_eq!(set, StatusCode::CONFLICT, "{body}");
        assert_eq!(next_push(&f, "after").await, Err(StatusCode::CONFLICT));
    }

    /// The land's last refusal in the fixture repo: its reasons.
    async fn last_refusal(f: &Fixture) -> Value {
        sqlx::query_scalar(
            "SELECT detail->'reasons' FROM audit_log WHERE community_id=$1 AND object_id=$2 \
             AND action='git_refused' ORDER BY seq DESC LIMIT 1",
        )
        .bind(f.tenant.community().as_uuid())
        .bind(
            super::super::super::land::coordinate(&f.owner.public_key().to_hex(), &f.repo)
                .to_string(),
        )
        .fetch_one(&f.pool)
        .await
        .unwrap()
    }

    /// Hold the next land in `f`'s community at its swap until `exp` has
    /// passed, while `work` runs.
    async fn lapse_at_swap<T>(f: &Fixture, exp: i64, work: tokio::task::JoinHandle<T>) -> T {
        let (arrived, release) = crate::nip_fi_test_hooks::git_swap_hook::arm(f.tenant.community());
        tokio::time::timeout(std::time::Duration::from_secs(60), arrived)
            .await
            .expect("the land reached its swap in time")
            .unwrap();
        outlive(exp).await;
        release.notify_one();
        work.await.unwrap()
    }

    /// A push whose assertion lapses after admission, while the land holds
    /// its locks, is refused at the swap under enforce: the client gets the
    /// door's expired-evidence answer, nothing moves, and the receipt says
    /// why. Off and shadow never fold the assertion in, so the same push
    /// lands as before.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_push_whose_assertion_lapses_before_the_swap_is_refused() {
        use buzz_auth::NipFiMode;
        let f = Fixture::new().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        sqlx::query("UPDATE communities SET host = $1 WHERE id = $2")
            .bind(addr.to_string())
            .bind(f.tenant.community().as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        let mut bound = (*f.state).clone();
        Arc::make_mut(&mut bound.config).bind_addr = addr;
        let bound = Arc::new(bound);
        let mode = Arc::new(std::sync::Mutex::new(nip_fi_state(&bound, NipFiMode::Off)));
        let serving = mode.clone();
        let signer = f.owner.clone();
        // One listener; each request is served by the state of the mode under test.
        // Inject a per-request endpoint- and method-bound NIP-98 proof on Git
        // Smart HTTP routes so Enforce mode verifies exact service binding while
        // the test controls the attached FI assertion expiry directly.
        let router = axum::Router::new()
            .fallback(move |mut request: Request<Body>| {
                let state = serving.lock().unwrap().clone();
                let signer = signer.clone();
                async move {
                    if request.uri().path().starts_with("/git/") {
                        let pq = request
                            .uri()
                            .path_and_query()
                            .map(|pq| pq.as_str())
                            .unwrap_or(request.uri().path());
                        let url = format!("http://{addr}{pq}");
                        let auth = token(&signer, request.method().as_str(), &url, None);
                        request
                            .headers_mut()
                            .insert(axum::http::header::AUTHORIZATION, auth.parse().unwrap());
                    }
                    super::super::super::transport::git_router(state.clone())
                        .merge(super::super::super::git_policy_router(state))
                        .oneshot(request)
                        .await
                        .unwrap()
                }
            })
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let owner = f.owner.public_key().to_hex();
        let repo_url = format!("http://{addr}/git/{owner}/{}", f.repo);
        let assertion_header = |exp: i64| {
            format!(
                "http.extraHeader={}: Bearer {}",
                buzz_auth::CLIENT_ATTACHED_HEADER,
                mint(&owner, None, exp)
            )
        };
        let assertion = assertion_header(chrono::Utc::now().timestamp() + 600);
        *mode.lock().unwrap() = nip_fi_state(&bound, NipFiMode::Enforce);
        git(
            f.scratch.path(),
            &["-c", &assertion, "clone", &repo_url, "clone"],
        )
        .await;
        let clone = f.scratch.path().join("clone");
        for (n, mode_under_test) in [NipFiMode::Enforce, NipFiMode::Off, NipFiMode::Shadow]
            .into_iter()
            .enumerate()
        {
            *mode.lock().unwrap() = nip_fi_state(&bound, mode_under_test);
            let branch = format!("lapse-{n}");
            git(&clone, &["checkout", "-q", "-B", &branch, "origin/main"]).await;
            git(
                &clone,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    &branch,
                ],
            )
            .await;
            let before = f.snapshot().await.digest;
            let exp = chrono::Utc::now().timestamp() + 4;
            let assertion = assertion_header(exp);
            let mut push = tokio::process::Command::new("git");
            push.current_dir(&clone).args([
                "-c",
                &assertion,
                "push",
                "--porcelain",
                "origin",
                &branch,
            ]);
            super::super::super::transport::harden_git_env(&mut push);
            let pushed = lapse_at_swap(&f, exp, tokio::spawn(push.output()))
                .await
                .unwrap();
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&pushed.stdout),
                String::from_utf8_lossy(&pushed.stderr)
            );
            if mode_under_test == NipFiMode::Enforce {
                assert!(!pushed.status.success(), "{mode_under_test:?}: {said}");
                assert!(said.contains("403"), "the door's expired answer: {said}");
                assert_eq!(f.snapshot().await.digest, before, "nothing moves");
                assert_eq!(
                    last_refusal(&f).await,
                    json!([{"reason": "nip_fi_expired"}])
                );
            } else {
                assert!(pushed.status.success(), "{mode_under_test:?}: {said}");
                assert_ne!(
                    f.snapshot().await.digest,
                    before,
                    "{mode_under_test:?} lands"
                );
            }
        }
        server.abort();
    }

    /// The default-branch door folds the assertion's deadline in the same
    /// way: one that lapses at the swap is the door's 403, and nothing moves.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn a_default_branch_change_whose_assertion_lapses_is_refused() {
        let f = Fixture::new().await;
        let before = f.snapshot().await.digest;
        let path = f.path();
        let body = json!({"branch": "main", "expected_manifest": before}).to_string();
        let exp = chrono::Utc::now().timestamp() + 3;
        let request = Request::builder()
            .method("POST")
            .uri(&path)
            .header("host", f.tenant.host())
            .header(
                "authorization",
                token(
                    &f.owner,
                    "POST",
                    &format!("http://{}{path}", f.tenant.host()),
                    Some(&body),
                ),
            )
            .header(
                buzz_auth::CLIENT_ATTACHED_HEADER,
                format!("Bearer {}", mint(&f.owner.public_key().to_hex(), None, exp)),
            )
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let router =
            crate::router::build_router(nip_fi_state(&f.state, buzz_auth::NipFiMode::Enforce));
        let answered = lapse_at_swap(&f, exp, tokio::spawn(router.oneshot(request)))
            .await
            .unwrap();
        assert!(answered.headers().get("www-authenticate").is_none());
        let (status, body) = response(answered).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "evidence rejected\n");
        assert_eq!(f.snapshot().await.digest, before, "nothing moves");
        assert_eq!(
            last_refusal(&f).await,
            json!([{"reason": "nip_fi_expired"}])
        );
    }

    /// Under enforce, an approval fills a human slot only when the assertion
    /// that admitted it called its signer a person: not an agent token whose
    /// owner was never recorded, not an approval admitted outside enforce,
    /// and not the same event replayed under a person's assertion. A
    /// person's approval still counts once that assertion lapses. Outside
    /// enforce every approval counts as before.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn under_enforce_only_a_verified_person_fills_a_review() {
        use super::super::super::land::{coordinate, Verdict};
        use buzz_auth::NipFiMode;
        use buzz_core::governance::{Evidence, EvidenceBody};
        let f = Fixture::new().await;
        let owner = f.owner.public_key().to_hex();
        let repo = coordinate(&owner, &f.repo);
        let community = f.tenant.community();
        let rules = r#"{"version":1,"body":{"type":"rules","rules":[{"id":"review","refs":["refs/heads/main"],"labels":{},"require":[{"type":"review","count":1,"group":null}]}]}}"#;
        f.govern(
            &f.owner,
            &format!("rules:{repo}"),
            &buzz_core::governance::ExpectedHead::Absent,
            rules,
        )
        .await;
        let _ = f.snapshot().await;
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &owner,
            &f.repo,
            super::super::super::hydrate::HydrationOptions {
                pack_cache: &f.state.git_pack_cache,
                scratch_dir: f.scratch.path(),
                max_pack_bytes: 4 * 1024 * 1024,
                max_repo_bytes: 8 * 1024 * 1024,
            },
        )
        .await
        .unwrap();
        let base = git(push.path(), &["rev-parse", "refs/heads/main"])
            .await
            .trim()
            .to_string();
        let x = git(
            push.path(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit-tree",
                &format!("{base}^{{tree}}"),
                "-p",
                &base,
                "-m",
                "x",
            ],
        )
        .await
        .trim()
        .to_string();
        git(push.path(), &["update-ref", "refs/heads/main", &x]).await;
        let enforced = Some(chrono::Utc::now() + chrono::Duration::hours(1));
        let land = |issuer_until| f.land_push_by(&f.owner, &push, &parent, issuer_until);
        let reviewer = || async {
            let key = Keys::generate();
            f.state
                .db
                .ensure_user(Scope::Home(community), key.public_key().as_bytes())
                .await
                .unwrap();
            f.state
                .db
                .add_member(
                    buzz_db::Scope::Channel(community, f.channel),
                    key.public_key().as_bytes(),
                    MemberRole::Admin,
                    Some(f.owner.public_key().as_bytes()),
                )
                .await
                .unwrap();
            key
        };
        let approval = |keys: &Keys| {
            Evidence {
                community: *community.as_uuid(),
                repo: repo.to_string(),
                git_ref: "refs/heads/main".into(),
                head: x.clone(),
                base: base.clone(),
                body: EvidenceBody::Approval { approved: true },
            }
            .builder()
            .unwrap()
            .sign_with_keys(keys)
            .unwrap()
        };
        // Submit `event` as `keys` through `POST /events` in `mode`, with
        // `assertion` attached.
        let submit = |mode, keys: &Keys, event: &nostr::Event, assertion: Option<String>| {
            let body = serde_json::to_string(event).unwrap();
            let url = crate::api::bridge::nip98_expected_url(
                &f.state.config.relay_url,
                &f.tenant,
                "/events",
            );
            let mut request = Request::builder()
                .method("POST")
                .uri("/events")
                .header("host", f.tenant.host())
                .header("authorization", token(keys, "POST", &url, Some(&body)))
                .header("content-type", "application/json");
            if let Some(assertion) = assertion {
                request = request.header(
                    buzz_auth::CLIENT_ATTACHED_HEADER,
                    format!("Bearer {assertion}"),
                );
            }
            let router = crate::router::build_router(nip_fi_state(&f.state, mode));
            let request = request.body(Body::from(body)).unwrap();
            async move {
                let (status, body) = response(router.oneshot(request).await.unwrap()).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(body["accepted"], true, "{body}");
            }
        };
        let later = chrono::Utc::now().timestamp() + 600;
        let refused = |label: &'static str| async move {
            assert!(
                matches!(land(enforced).await, Verdict::Refused(_)),
                "{label}"
            );
        };
        refused("no approval").await;

        // An agent token's approval, its owner record since cleared: the
        // gate now takes its key for a person.
        let agent = reviewer().await;
        let agent_hex = agent.public_key().to_hex();
        let owner_of_agent = Keys::generate().public_key().to_hex();
        let event = approval(&agent);
        submit(
            NipFiMode::Enforce,
            &agent,
            &event,
            Some(mint(&agent_hex, Some(&owner_of_agent), later)),
        )
        .await;
        sqlx::query("UPDATE users SET agent_owner_pubkey=NULL WHERE community_id=$1 AND pubkey=$2")
            .bind(community.as_uuid())
            .bind(agent.public_key().to_bytes().to_vec())
            .execute(&f.pool)
            .await
            .unwrap();
        refused("an agent never fills a human slot").await;

        // Admitted outside enforce, then replayed under a person's assertion.
        let unattested = reviewer().await;
        let event = approval(&unattested);
        submit(NipFiMode::Off, &unattested, &event, None).await;
        refused("an approval admitted in off").await;
        let unattested_hex = unattested.public_key().to_hex();
        submit(
            NipFiMode::Enforce,
            &unattested,
            &event,
            Some(mint(&unattested_hex, None, later)),
        )
        .await;
        refused("a replay keeps the class first recorded").await;

        // A verified person, whose assertion has lapsed by the land.
        let person = reviewer().await;
        let exp = chrono::Utc::now().timestamp() + 2;
        submit(
            NipFiMode::Enforce,
            &person,
            &approval(&person),
            Some(mint(&person.public_key().to_hex(), None, exp)),
        )
        .await;
        outlive(exp).await;
        assert_eq!(
            land(enforced).await,
            Verdict::Landed,
            "a person's approval outlives its assertion"
        );
    }

    /// With two unexpiring grants (push and manage) and no floor, a plain push
    /// must land under the weakest sufficient route (`member`), not inflate the
    /// audit role to `admin`.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn two_unexpiring_grants_without_floor_land_plain_push_as_member() {
        use super::super::super::land::{coordinate, Verdict};

        let f = Fixture::new().await;
        let community = f.tenant.community();
        let agent = Keys::generate();
        f.state
            .db
            .ensure_user(Scope::Home(community), agent.public_key().as_bytes())
            .await
            .unwrap();
        assert!(f
            .state
            .db
            .set_agent_owner(
                Scope::Home(community),
                agent.public_key().as_bytes(),
                f.owner.public_key().as_bytes(),
            )
            .await
            .unwrap());
        let repo = coordinate(&f.owner.public_key().to_hex(), &f.repo);
        // No floor installed; grant both unexpiring `push` and `manage`.
        for level in ["push", "manage"] {
            super::super::super::authority::test_grants::give(
                &f.pool,
                community,
                f.owner.public_key().as_bytes(),
                agent.public_key().as_bytes(),
                Some(&repo),
                level,
                None,
            )
            .await;
        }
        let _ = f.snapshot().await;
        let (push, parent) = super::super::super::hydrate::hydrate_for_write(
            &f.state.git_store,
            &f.tenant,
            &f.owner.public_key().to_hex(),
            &f.repo,
            super::super::super::hydrate::HydrationOptions {
                pack_cache: &f.state.git_pack_cache,
                scratch_dir: f.scratch.path(),
                max_pack_bytes: 1024 * 1024,
                max_repo_bytes: 2 * 1024 * 1024,
            },
        )
        .await
        .unwrap();
        git(
            push.path(),
            &["update-ref", "refs/heads/plain", "refs/heads/main"],
        )
        .await;
        assert_eq!(
            f.land_push_as(&agent, &push, &parent).await,
            Verdict::Landed
        );
        let role: String = sqlx::query_scalar(
            "SELECT detail->>'role' FROM audit_log \
             WHERE community_id = $1 AND object_id = $2 AND action = 'git_landed' \
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(community.as_uuid())
        .bind(repo.to_string())
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            role, "member",
            "plain push with unexpiring push+manage grants must credit member, not admin"
        );
    }

    /// Read the committed delegation ceiling straight from `audit_log` JSON
    /// without calling production's `repo_delegation_ceiling` or
    /// `delegation_ceiling`, so conformance replay receives an independent witness.
    async fn read_committed_cap_independently(
        pool: &sqlx::PgPool,
        community: buzz_core::CommunityId,
        repo: &buzz_core::governance::RepoCoordinate,
    ) -> buzz_conformance::git_land::Role {
        use buzz_conformance::git_land::Role;
        let load = |doc: String| async move {
            let content: Option<String> = sqlx::query_scalar(
                "SELECT detail->'state'->>'content' FROM audit_log \
                 WHERE community_id = $1 AND action = 'governance_changed' \
                 AND detail->>'document' = $2 ORDER BY seq DESC LIMIT 1",
            )
            .bind(community.as_uuid())
            .bind(doc)
            .fetch_optional(pool)
            .await
            .unwrap();
            content.map(|raw| serde_json::from_str::<serde_json::Value>(&raw).unwrap())
        };
        let Some(floor_doc) = load("floor".into()).await else {
            return Role::Admin;
        };
        let floor_labels = floor_doc["body"]["labels"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let repo_labels_doc = load(format!("labels:{repo}")).await;
        let effective: std::collections::BTreeMap<String, String> = match repo_labels_doc {
            Some(doc) => doc["body"]["values"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect(),
            None => floor_labels
                .iter()
                .filter_map(|(k, def)| Some((k.clone(), def.get("default")?.as_str()?.to_string())))
                .collect(),
        };
        let mut ceiling = Role::Admin;
        for (name, def) in &floor_labels {
            let Some(active) = effective.get(name) else {
                continue;
            };
            let Some(level) = def
                .get("max_grant")
                .and_then(|m| m.get(active))
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            let cap = match level {
                "read" => Role::Guest,
                "push" => Role::Member,
                "manage" => Role::Admin,
                other => panic!("unexpected max_grant level in audit_log: {other}"),
            };
            ceiling = ceiling.min(cap);
        }
        ceiling
    }

    /// Two-client delegation-cap live laps over real Git HTTP transport:
    /// 1. Over-cap repo-scoped grant is refused at admission.
    /// 2. A push lands under a `push` cap; then an in-flight push pauses after
    ///    receive-pack preflight and pre-receive hook succeed, the floor cap is
    ///    lowered to `read`, an independent raw-SQL `CapSet` witness is recorded,
    ///    and final `land` refuses the push with original `grant_level: member`,
    ///    `cap: guest`, zero `Land`, unchanged refs, followed by a successful
    ///    read on the same grant. The unedited raw `VecLandTracer` trace passes
    ///    `check_land_trace` (and a mutated stale-cap copy fails it).
    /// 3. A fresh push after the cap lowers is refused at receive-pack preflight
    ///    with no `Decide` emitted.
    /// 4. A direct channel member with no grant is unaffected by the `read` cap.
    #[tokio::test]
    #[ignore = "requires isolated Postgres, Redis and MinIO"]
    async fn delegation_cap_live_laps_and_lowered_cap_replay() {
        use super::super::super::land::coordinate;
        use buzz_conformance::git_land::{
            check_land_trace, Authority, ChannelRole, LandAction, LandStep, LandTracer,
            LandVerdict as TraceVerdict, ReadOutcome, Role,
        };
        use buzz_core::governance::{grant_command_builder, ExpectedHead, GrantAction, GrantScope};

        let mut f = Fixture::new().await;
        let community = f.tenant.community();
        let owner_hex = f.owner.public_key().to_hex();
        let repo = coordinate(&owner_hex, &f.repo);

        // Agent owned by f.owner (channel admin), with NO direct channel role.
        let agent = Keys::generate();
        f.state
            .db
            .ensure_user(Scope::Home(community), agent.public_key().as_bytes())
            .await
            .unwrap();
        assert!(f
            .state
            .db
            .set_agent_owner(
                Scope::Home(community),
                agent.public_key().as_bytes(),
                f.owner.public_key().as_bytes(),
            )
            .await
            .unwrap());

        // Make f.owner a relay admin so it can publish Floor documents.
        sqlx::query(
            "INSERT INTO relay_members (community_id, pubkey, role) VALUES ($1, $2, 'admin') \
             ON CONFLICT (community_id, pubkey) DO UPDATE SET role = 'admin'",
        )
        .bind(community.as_uuid())
        .bind(&owner_hex)
        .execute(&f.pool)
        .await
        .unwrap();

        // Bind a real HTTP listener serving both git transport and policy hooks,
        // with a live VecLandTracer wired into AppState.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        sqlx::query("UPDATE communities SET host = $1 WHERE id = $2")
            .bind(addr.to_string())
            .bind(community.as_uuid())
            .execute(&f.pool)
            .await
            .unwrap();
        let tracer = Arc::new(VecLandTracer::default());
        let mut state = (*f.state).clone();
        Arc::make_mut(&mut state.config).bind_addr = addr;
        state.land_tracer = tracer.clone();
        let state = Arc::new(state);
        f.state = state.clone();
        // Observe the actual POST, independently of Git's exit status and
        // the preceding info/refs advertisement.
        let post_status = Arc::new(std::sync::Mutex::new(None));
        let observed = post_status.clone();
        let router = super::super::super::transport::git_router(state.clone())
            .merge(super::super::super::git_policy_router(state.clone()))
            .layer(axum::middleware::map_response(
                move |method: axum::http::Method, uri: axum::http::Uri, response: Response| {
                    if method == axum::http::Method::POST
                        && uri.path().ends_with("/git-receive-pack")
                    {
                        *observed.lock().unwrap() = Some(response.status());
                    }
                    std::future::ready(response)
                },
            ))
            .into_make_service_with_connect_info::<std::net::SocketAddr>();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let repo_url = format!("http://{addr}/git/{owner_hex}/{}", f.repo);
        let auth_arg = |key: &Keys| {
            format!(
                "http.extraHeader=Authorization: {}",
                token(key, "GET", &repo_url, None)
            )
        };
        let git_id = [
            "-c",
            "user.name=lap",
            "-c",
            "user.email=lap@example.invalid",
        ];

        // Reconcile the fixture manifest and clone before starting the traced lap.
        let _ = f.snapshot().await;
        git(
            f.scratch.path(),
            &["-c", &auth_arg(&f.owner), "clone", &repo_url, "agent_clone"],
        )
        .await;
        git(
            f.scratch.path(),
            &[
                "-c",
                &auth_arg(&f.member),
                "clone",
                &repo_url,
                "member_clone",
            ],
        )
        .await;
        let agent_clone = f.scratch.path().join("agent_clone");
        let member_clone = f.scratch.path().join("member_clone");
        git(
            &agent_clone,
            &["checkout", "-q", "-B", "main", "origin/main"],
        )
        .await;
        git(
            &member_clone,
            &["checkout", "-q", "-B", "main", "origin/main"],
        )
        .await;
        let _ = tracer.take();

        // Floor v1: default label tier=prod capped at `push`.
        let floor_v1 = r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{"tier":{"values":["prod"],"default":"prod","max_grant":{"prod":"push"}}},"max_grant_seconds":3600}}"#;
        let floor_v1_head = f
            .govern(&f.owner, "floor", &ExpectedHead::Absent, floor_v1)
            .await;
        let cap_v1 = read_committed_cap_independently(&f.pool, community, &repo).await;
        assert_eq!(cap_v1, Role::Member);
        tracer.record(LandStep::new(LandAction::CapSet {
            repo: buzz_conformance::OpaqueId(repo.to_string()),
            cap: cap_v1,
        }));

        // Lap 1: over-cap repo-scoped grant (`manage` above `push` ceiling) is refused.
        let submit_grant = |level: GrantAction| {
            let exp = nostr::Timestamp::now().as_secs() + 1800;
            let event = grant_command_builder(
                *community.as_uuid(),
                &GrantScope::Repo(repo.clone()),
                &agent.public_key(),
                level,
                Some(exp),
            )
            .unwrap()
            .sign_with_keys(&f.owner)
            .unwrap();
            let auth = crate::handlers::ingest::IngestAuth::Http {
                pubkey: f.owner.public_key(),
                scopes: vec![buzz_auth::Scope::ReposWrite],
                auth_method: crate::handlers::ingest::HttpAuthMethod::Nip98,
                issuer: None,
            };
            let state = f.state.clone();
            let tenant = f.tenant.clone();
            async move { crate::handlers::ingest::ingest_event(&state, &tenant, event, auth).await }
        };
        let over_cap = submit_grant(GrantAction::Manage).await.map(|_| ());
        assert!(
            matches!(
                over_cap,
                Err(crate::handlers::ingest::IngestError::AuthFailed(ref msg))
                    if msg.contains("caps delegated grants at push")
            ),
            "manage grant above push ceiling must be refused at admission: {over_cap:?}"
        );
        submit_grant(GrantAction::Push)
            .await
            .expect("push grant at push ceiling accepted");

        // Push 1 (p1): agent pushes cleanly over real HTTP git push under `push` cap.
        git(
            &agent_clone,
            &[&git_id[..], &["commit", "--allow-empty", "-qm", "p1"]].concat(),
        )
        .await;
        let p1 = git(&agent_clone, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        git(
            &agent_clone,
            &["-c", &auth_arg(&agent), "push", "origin", "main"],
        )
        .await;

        let remote_main = |key: &Keys| {
            let auth = auth_arg(key);
            let url = repo_url.clone();
            let dir = f.scratch.path().to_path_buf();
            async move {
                let mut cmd = tokio::process::Command::new("git");
                cmd.current_dir(&dir)
                    .args(["-c", &auth, "ls-remote", &url, "refs/heads/main"]);
                super::super::super::transport::harden_git_env(&mut cmd);
                let out = cmd.output().await.unwrap();
                assert!(
                    out.status.success(),
                    "ls-remote failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8(out.stdout)
                    .unwrap()
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_string()
            }
        };
        assert_eq!(remote_main(&f.owner).await, p1, "p1 must land on main");

        // Lap 2b: in-flight push (p2) passes receive-pack Member preflight, pack
        // upload, pre-receive hook, and prepare_publish, then pauses right before
        // `land::land`. Lower the floor cap to `read` before releasing.
        git(
            &agent_clone,
            &[&git_id[..], &["commit", "--allow-empty", "-qm", "p2"]].concat(),
        )
        .await;
        let (arrived_rx, release) = crate::nip_fi_test_hooks::git_before_land_hook::arm(community);
        let agent_auth_p2 = auth_arg(&agent);
        let agent_clone_p2 = agent_clone.clone();
        let in_flight = tokio::spawn(async move {
            let mut cmd = tokio::process::Command::new("git");
            cmd.current_dir(&agent_clone_p2)
                .args(["-c", &agent_auth_p2, "push", "origin", "main"]);
            super::super::super::transport::harden_git_env(&mut cmd);
            cmd.output().await.unwrap()
        });
        tokio::time::timeout(std::time::Duration::from_secs(15), arrived_rx)
            .await
            .expect("in-flight push did not reach before_git_land after hook success")
            .expect("before_git_land sender dropped");

        // Commit Floor v2 lowering `prod` max_grant to `read`.
        let floor_v2 = r#"{"version":1,"body":{"type":"floor","rules":[],"labels":{"tier":{"values":["prod"],"default":"prod","max_grant":{"prod":"read"}}},"max_grant_seconds":3600}}"#;
        let _ = f
            .govern(
                &f.owner,
                "floor",
                &ExpectedHead::Event(floor_v1_head.to_hex()),
                floor_v2,
            )
            .await;

        // Independent storage witness: read committed `audit_log` directly without
        // calling `repo_delegation_ceiling` or `delegation_ceiling`.
        let cap_v2 = read_committed_cap_independently(&f.pool, community, &repo).await;
        assert_eq!(
            cap_v2,
            Role::Guest,
            "independent witness must observe read cap"
        );
        tracer.record(LandStep::new(LandAction::CapSet {
            repo: buzz_conformance::OpaqueId(repo.to_string()),
            cap: cap_v2,
        }));

        // Resume final land: it must refuse p2 and leave refs unchanged.
        release.notify_one();
        let p2_out = tokio::time::timeout(std::time::Duration::from_secs(15), in_flight)
            .await
            .expect("in-flight push timed out after release")
            .unwrap();
        assert!(
            !p2_out.status.success(),
            "in-flight push p2 must be refused by final land after cap lowers: stdout={} stderr={}",
            String::from_utf8_lossy(&p2_out.stdout),
            String::from_utf8_lossy(&p2_out.stderr),
        );
        assert_eq!(
            remote_main(&f.owner).await,
            p1,
            "refused in-flight push must leave main at p1"
        );

        // Subsequent read by the agent on the exact same original push grant succeeds.
        assert_eq!(
            remote_main(&agent).await,
            p1,
            "agent read on original push grant must still succeed under read cap"
        );

        // Capture the raw unedited trace and verify conformance + exact authority shape.
        let steps = tracer.take();
        if let Ok(path) = std::env::var("BUZZ_PR3_LAP_TRACE_PATH") {
            let mut out = String::new();
            for step in &steps {
                out.push_str(&serde_json::to_string(step).unwrap());
                out.push('\n');
            }
            if let Some(parent) = std::path::Path::new(&path).parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, out).unwrap();
        }
        check_land_trace(&steps, &["decide", "land", "receipt", "read", "cap_set"])
            .expect("unedited live lap trace must pass check_land_trace");

        let expected_authority = Authority::Read {
            admitted: true,
            own_role: ChannelRole::Ranked(Role::None),
            owner_role: Some(ChannelRole::Ranked(Role::Admin)),
            grant_level: Role::Member,
            cap: Role::Guest,
        };
        let cap_v2_idx = steps
            .iter()
            .rposition(|s| {
                matches!(
                    s.action,
                    LandAction::CapSet {
                        cap: Role::Guest,
                        ..
                    }
                )
            })
            .expect("CapSet(Guest) step present");
        let after_lower = &steps[cap_v2_idx + 1..];
        let denied_decide = after_lower
            .iter()
            .find_map(|s| match &s.action {
                LandAction::Decide {
                    verdict, authority, ..
                } => Some((verdict, authority)),
                _ => None,
            })
            .expect("denied Decide after CapSet(Guest)");
        assert_eq!(*denied_decide.0, TraceVerdict::Deny);
        assert_eq!(
            *denied_decide.1, expected_authority,
            "denied Decide must preserve original push grant and lowered read cap"
        );
        assert!(
            !after_lower
                .iter()
                .any(|s| matches!(s.action, LandAction::Land { .. })),
            "no Land step may appear after CapSet(Guest)"
        );
        let agent_read = after_lower
            .iter()
            .filter_map(|s| match &s.action {
                LandAction::Read {
                    authority, outcome, ..
                } if *authority == expected_authority => Some(*outcome),
                _ => None,
            })
            .next()
            .expect("shown agent Read with grant_level=member and cap=guest");
        assert_eq!(agent_read, ReadOutcome::Shown);

        // Mutation control on the real trace: flipping the post-lowering Decide cap
        // back to Member must fail check_land_trace with StateMismatch.
        let mut mutated = steps.clone();
        for step in &mut mutated[cap_v2_idx + 1..] {
            if let LandAction::Decide {
                authority: Authority::Read { cap, .. },
                ..
            } = &mut step.action
            {
                *cap = Role::Member;
            }
        }
        assert!(
            matches!(
                check_land_trace(&mutated, &["decide", "land", "receipt", "read", "cap_set"]),
                Err(buzz_conformance::transitions::TransitionError::StateMismatch { .. })
            ),
            "stale-cap mutation on real trace must fail StateMismatch"
        );

        // Lap 2a: a fresh push after the cap lowers is refused at receive-pack
        // Member preflight (client-visible refusal, no land Decide emitted).
        let mut fresh_push = tokio::process::Command::new("git");
        fresh_push.current_dir(&agent_clone).args([
            "-c",
            &auth_arg(&agent),
            "push",
            "origin",
            "main",
        ]);
        super::super::super::transport::harden_git_env(&mut fresh_push);
        *post_status.lock().unwrap() = None;
        let fresh_out = fresh_push.output().await.unwrap();
        assert_eq!(
            *post_status.lock().unwrap(),
            Some(StatusCode::NOT_FOUND),
            "fresh receive-pack POST must return 404 before the hook"
        );
        assert!(
            !fresh_out.status.success(),
            "fresh push after read cap must be refused at receive-pack preflight"
        );
        let fresh_steps = tracer.take();
        assert!(
            !fresh_steps
                .iter()
                .any(|s| matches!(s.action, LandAction::Decide { .. })),
            "preflight refusal must happen before land Decide"
        );
        assert_eq!(
            remote_main(&f.owner).await,
            p1,
            "fresh refused push must leave main at p1"
        );

        // Lap 3: a direct channel member with no grant is unaffected by the `read` cap.
        git(
            &member_clone,
            &[
                "-c",
                &auth_arg(&f.member),
                "pull",
                "--ff-only",
                "origin",
                "main",
            ],
        )
        .await;
        git(
            &member_clone,
            &[&git_id[..], &["commit", "--allow-empty", "-qm", "p3"]].concat(),
        )
        .await;
        let p3 = git(&member_clone, &["rev-parse", "HEAD"])
            .await
            .trim()
            .to_string();
        git(
            &member_clone,
            &["-c", &auth_arg(&f.member), "push", "origin", "main"],
        )
        .await;
        assert_eq!(
            remote_main(&f.owner).await,
            p3,
            "direct member with no grant must land p3 under read delegation cap"
        );

        server.abort();
    }
}
