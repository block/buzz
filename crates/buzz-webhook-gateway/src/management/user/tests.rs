use super::*;
use crate::signer::GatewayKeySigner;
use crate::{
    http::IntakeLimits,
    intake::RateLimiter,
    postgres::PostgresStore,
    secrets::{SecretKey, SecretKeyring},
    store::{MemoryStore, Store},
};
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use axum::{routing::post, Json};
use nostr::{EventBuilder, Keys};
use std::sync::{atomic::AtomicBool, RwLock};
use tower::ServiceExt;

fn profile_builder(owner: &Keys, agent: &Keys, conditions: &str) -> EventBuilder {
    let json = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), conditions).unwrap();
    let tag = buzz_sdk::nip_oa::parse_auth_tag(&json).unwrap();
    EventBuilder::new(Kind::Metadata, "{}").tag(tag)
}

fn profile(owner: &Keys, agent: &Keys, conditions: &str) -> Event {
    profile_builder(owner, agent, conditions)
        .tag(nostr::Tag::hashtag("buzz:integration-source"))
        .sign_with_keys(agent)
        .unwrap()
}

#[test]
fn profile_requires_both_signatures_and_current_conditions() {
    let agent = Keys::generate();
    let owner = Keys::generate();
    let now = Timestamp::now();
    let valid = profile(&owner, &agent, "kind=0");
    assert_eq!(
        individual_owner(&valid, agent.public_key(), now),
        Some(owner.public_key())
    );
    assert_eq!(individual_owner(&valid, owner.public_key(), now), None);
    let mut tampered = valid.clone();
    tampered.content.push('x');
    assert_eq!(individual_owner(&tampered, agent.public_key(), now), None);
    let expired = profile(&owner, &agent, &format!("created_at<{}", now.as_secs() + 1));
    assert_eq!(
        individual_owner(
            &expired,
            agent.public_key(),
            Timestamp::from_secs(now.as_secs() + 1)
        ),
        None
    );
    assert_eq!(
        individual_owner(&profile(&owner, &agent, "kind=9"), agent.public_key(), now),
        None
    );
}

// Exercise the actual public router, live profile read and NIP-98 proof, including two
// gateway instances sharing durable state. The relay fixture only serves its latest profile.
async fn exercise(store: Arc<dyn Store>) {
    let agent = Keys::generate();
    let owner = Keys::generate();
    let stranger = Keys::generate();
    let profile = Arc::new(RwLock::new(vec![profile(&owner, &agent, "")]));
    let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = relay.local_addr().unwrap().to_string();
    let reader = Keys::generate();
    let reader_pub = reader.public_key();
    let expected_agent = agent.public_key();
    let url = Url::parse(&format!("http://{address}/query")).unwrap();
    let latest = profile.clone();
    let seen = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let relay = tokio::spawn(async move {
        let router = Router::new().route(
            "/query",
            post(move |headers: HeaderMap, body: Bytes| async move {
                let signer = verify_auth_header(
                    headers[AUTHORIZATION].to_str().unwrap(),
                    &url,
                    HttpMethod::POST,
                    Timestamp::now(),
                    Some(&body),
                )
                .unwrap();
                assert_eq!(signer, reader_pub);
                let proof = headers[AUTHORIZATION]
                    .to_str()
                    .unwrap()
                    .strip_prefix("Nostr ")
                    .unwrap();
                let event = Event::from_json(STANDARD.decode(proof).unwrap()).unwrap();
                assert!(
                    seen.lock().unwrap().insert(event.id),
                    "replayed relay query proof"
                );
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    serde_json::json!([{"authors":[expected_agent],"kinds":[0],"limit":1}])
                );
                Json(latest.read().unwrap().clone())
            }),
        );
        axum::serve(relay, router).await.unwrap();
    });
    let origin = "https://gateway.example.org";
    let state = AppState {
        store: store.clone(),
        secrets: Arc::new(
            SecretKeyring::new(vec![SecretKey::new("test", &[5; 32]).unwrap()]).unwrap(),
        ),
        user_management: Some(Arc::new(
            UserManagement::new(
                HashMap::from([
                    (origin.into(), address.clone()),
                    (
                        "https://other.example.org".into(),
                        "other-relay.example.org".into(),
                    ),
                ]),
                RelayScheme::Http,
                Arc::new(GatewayKeySigner::new(reader)),
            )
            .unwrap(),
        )),
        relay_pubkeys: Arc::new(vec![]),
        intake: IntakeLimits {
            max_body_bytes: 1024,
            timestamp_tolerance_seconds: 30,
        },
        rate_limiter: Arc::new(RateLimiter::new(100)),
        now: chrono::Utc::now,
        accepting: Arc::new(AtomicBool::new(true)),
        public_scheme: RelayScheme::Https,
    };
    let (first, _) = crate::router(state.clone());
    let (second, _) = crate::router(state);
    let id = Uuid::new_v4();
    let path = format!("/v1/integrations/{id}");
    let mut config = serde_json::json!({"operation_id":Uuid::new_v4(),"revision":1,"source_agent":agent.public_key(),"delivery_mode":"channel_subscriptions","provider":"github","message_expr":"payload.message","secret":"example-test-secret"});
    let send = |app: Router, route: String, header: String, body: Vec<u8>| async move {
        let req = Request::put(route)
            .header("host", "gateway.example.org")
            .header(AUTHORIZATION, header)
            .body(Body::from(body))
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        (
            status,
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        )
    };
    let auth = |key, path: &str, body: &[u8]| {
        super::super::tests::signed_header(key, "PUT", &format!("{origin}{path}"), Some(body))
    };
    let body = serde_json::to_vec(&config).unwrap();
    // A public owner cannot adopt a registration created by a trusted relay.
    let legacy_id = Uuid::new_v4();
    let legacy = Operation {
        operation_id: Uuid::new_v4(),
        integration_id: legacy_id,
        revision: 1,
        mutation: Mutation::PutIntegration {
            registration: None,
            provider: Provider::Github,
            config: IntegrationConfig::default(),
            community_host: address.clone(),
        },
    };
    store.apply(legacy, chrono::Utc::now()).await.unwrap();
    let legacy_path = format!("/v1/integrations/{legacy_id}");
    let mut edit_legacy = config.clone();
    edit_legacy["revision"] = 2.into();
    let edit_body = serde_json::to_vec(&edit_legacy).unwrap();
    assert_eq!(
        send(
            first.clone(),
            legacy_path.clone(),
            auth(&owner, &legacy_path, &edit_body),
            edit_body
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let mut no_secret = config.clone();
    no_secret.as_object_mut().unwrap().remove("secret");
    let incomplete = serde_json::to_vec(&no_secret).unwrap();
    assert_eq!(
        send(
            first.clone(),
            path.clone(),
            auth(&owner, &path, &incomplete),
            incomplete
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert!(store.integration(id).await.unwrap().is_none());
    let proof = auth(&owner, &path, &body);
    assert_eq!(
        send(
            first.clone(),
            path.clone(),
            auth(&stranger, &path, &body),
            body.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let wrong_origin = super::super::tests::signed_header(
        &owner,
        "PUT",
        &format!("https://other.example.org{path}"),
        Some(&body),
    );
    assert_eq!(
        send(first.clone(), path.clone(), wrong_origin, body.clone())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(first.clone(), path.clone(), proof.clone(), b"{}".to_vec())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, created) = send(first.clone(), path.clone(), proof.clone(), body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["has_secret"], true);
    assert!(!created.to_string().contains("example-test-secret"));
    assert_eq!(
        send(second.clone(), path.clone(), proof, body.clone())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(
            second.clone(),
            path.clone(),
            auth(&owner, &path, &body),
            body.clone()
        )
        .await
        .1,
        created
    );
    // Old profiles can still carry a mode tag. The registration owns routing.
    profile.write().unwrap()[0] = profile_builder(&owner, &agent, "")
        .tag(nostr::Tag::hashtag("buzz:integration-source"))
        .tag(nostr::Tag::parse(["delivery_mode", "caller_selects_channel"]).unwrap())
        .sign_with_keys(&agent)
        .unwrap();
    assert_eq!(
        send(
            second.clone(),
            path.clone(),
            auth(&owner, &path, &body),
            body.clone()
        )
        .await
        .1,
        created
    );
    let mut different_mode = config.clone();
    different_mode["operation_id"] = Uuid::new_v4().to_string().into();
    different_mode["revision"] = 2.into();
    different_mode["delivery_mode"] = "caller_selects_channel".into();
    different_mode["channel_expr"] = "payload.channel_id".into();
    let changed_body = serde_json::to_vec(&different_mode).unwrap();
    let (status, refused) = send(
        second.clone(),
        path.clone(),
        auth(&owner, &path, &changed_body),
        changed_body,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(refused["error"], "delivery_mode_immutable");
    let other = format!("/v1/integrations/{}", Uuid::new_v4());
    config["operation_id"] = Uuid::new_v4().to_string().into();
    let body = serde_json::to_vec(&config).unwrap();
    assert_eq!(
        send(
            first.clone(),
            other.clone(),
            auth(&owner, &other, &body),
            body
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    config["revision"] = 2.into();
    config.as_object_mut().unwrap().remove("secret");
    config["message_expr"] = "payload.updated".into();
    let body = serde_json::to_vec(&config).unwrap();
    assert_eq!(
        send(
            first.clone(),
            path.clone(),
            auth(&owner, &path, &body),
            body.clone()
        )
        .await
        .0,
        StatusCode::OK
    );
    profile.write().unwrap()[0] = profile_builder(&owner, &agent, "")
        .sign_with_keys(&agent)
        .unwrap();
    let (status, refused) = send(
        second.clone(),
        path.clone(),
        auth(&owner, &path, &body),
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(refused["error"], "invalid_source_profile");
    profile.write().unwrap().clear();
    assert_eq!(
        send(
            second.clone(),
            path.clone(),
            auth(&owner, &path, &body),
            body.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(store.integration(id).await.unwrap().unwrap().revision, 2);

    let management = |app: Router, key: &Keys, host: &str, method: &str, path: &str| {
        let proof = super::super::tests::signed_header(
            key,
            method,
            &format!("https://{host}{path}"),
            Some(b""),
        );
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", host)
            .header(AUTHORIZATION, proof)
            .body(Body::empty())
            .unwrap();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 65536).await.unwrap();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            )
        }
    };
    let host = "gateway.example.org";
    let list_path = "/v1/integrations";
    let delete_path = format!("{path}/delete");
    let (status, list) = management(first.clone(), &owner, host, "GET", list_path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        list,
        serde_json::json!({
            "integrations": [{
                "id": id,
                "source_agent": agent.public_key(),
                "provider": "github",
                "delivery_url": created["delivery_url"],
            }],
            "next": null,
        })
    );
    for (key, host) in [(&stranger, host), (&owner, "other.example.org")] {
        let (status, list) = management(first.clone(), key, host, "GET", list_path).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list["integrations"], serde_json::json!([]));
        assert_eq!(
            management(first.clone(), key, host, "POST", &delete_path)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        management(
            first.clone(),
            &owner,
            host,
            "GET",
            &format!("{list_path}?after={id}")
        )
        .await
        .1["integrations"],
        serde_json::json!([])
    );
    assert!(!store
        .verifying_secrets(id, chrono::Utc::now())
        .await
        .unwrap()
        .is_empty());
    for app in [first.clone(), second.clone()] {
        assert_eq!(
            management(app, &owner, host, "POST", &delete_path).await,
            (StatusCode::OK, serde_json::json!({"deleted": true}))
        );
    }
    assert!(store.integration(id).await.unwrap().is_none());
    assert!(store
        .verifying_secrets(id, chrono::Utc::now())
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        management(first.clone(), &owner, host, "GET", list_path)
            .await
            .1["integrations"],
        serde_json::json!([])
    );
    profile
        .write()
        .unwrap()
        .push(super::tests::profile(&owner, &agent, ""));
    assert_eq!(
        send(second, path.clone(), auth(&owner, &path, &body), body)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    relay.abort();
}

#[tokio::test]
async fn public_put_checks_ownership_and_replay() {
    exercise(Arc::new(MemoryStore::default())).await;
}

#[tokio::test]
#[ignore = "requires BUZZ_TEST_DATABASE_URL pointing to a scratch database"]
async fn public_put_postgres() {
    let pool = sqlx::PgPool::connect(&std::env::var("BUZZ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    PostgresStore::migrate_scratch(&pool).await.unwrap();
    exercise(Arc::new(PostgresStore::new(pool))).await;
}

const ORIGIN: &str = "https://gateway.example.org";

struct Harness {
    app: Router,
    store: Arc<MemoryStore>,
    owner: Keys,
    agent: Keys,
    relay: tokio::task::JoinHandle<()>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.relay.abort();
    }
}

impl Harness {
    async fn new() -> Self {
        let agent = Keys::generate();
        let owner = Keys::generate();
        let profile = profile(&owner, &agent, "");
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = relay.local_addr().unwrap().to_string();
        let relay = tokio::spawn(async move {
            let router = Router::new().route(
                "/query",
                post(move || {
                    let profile = profile.clone();
                    async move { Json(vec![profile]) }
                }),
            );
            axum::serve(relay, router).await.unwrap();
        });
        let store = Arc::new(MemoryStore::default());
        let state = AppState {
            store: store.clone(),
            secrets: Arc::new(
                SecretKeyring::new(vec![SecretKey::new("test", &[5; 32]).unwrap()]).unwrap(),
            ),
            user_management: Some(Arc::new(
                UserManagement::new(
                    HashMap::from([(ORIGIN.into(), address)]),
                    RelayScheme::Http,
                    Arc::new(GatewayKeySigner::new(Keys::generate())),
                )
                .unwrap(),
            )),
            relay_pubkeys: Arc::new(vec![]),
            intake: IntakeLimits {
                max_body_bytes: 1024,
                timestamp_tolerance_seconds: 30,
            },
            rate_limiter: Arc::new(RateLimiter::new(100)),
            now: chrono::Utc::now,
            accepting: Arc::new(AtomicBool::new(true)),
            public_scheme: RelayScheme::Https,
        };
        let (app, _) = crate::router(state);
        Self {
            app,
            store,
            owner,
            agent,
            relay,
        }
    }

    async fn put(&self, id: Uuid, body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
        let body = serde_json::to_vec(body).unwrap();
        let header = super::super::tests::signed_header(
            &self.owner,
            "PUT",
            &format!("{ORIGIN}/v1/integrations/{id}"),
            Some(&body),
        );
        let request = Request::put(format!("/v1/integrations/{id}"))
            .header("host", "gateway.example.org")
            .header(AUTHORIZATION, header)
            .body(Body::from(body))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    fn configure(&self, provider: &str, revision: i64) -> serde_json::Value {
        serde_json::json!({
            "operation_id": Uuid::new_v4(),
            "revision": revision,
            "source_agent": self.agent.public_key(),
            "delivery_mode": "channel_subscriptions",
            "provider": provider,
            "message_expr": "payload.message",
        })
    }
}

#[tokio::test]
async fn secret_can_be_added_after_creation_with_the_next_revision() {
    let h = Harness::new().await;
    let id = Uuid::new_v4();
    let (status, created) = h.put(id, &h.configure("pagerduty", 1)).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["has_secret"], false);
    assert_eq!(
        created["delivery_url"],
        format!(
            "https://{}/webhooks/{id}",
            h.store
                .integration(id)
                .await
                .unwrap()
                .unwrap()
                .community_host
        )
    );

    let mut with_secret = h.configure("pagerduty", 2);
    with_secret["secret"] = "provider-generated-secret".into();
    let (status, updated) = h.put(id, &with_secret).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["has_secret"], true);
    assert_eq!(updated["revision"], 2);
    assert!(updated["delivery_url"].is_string());
    assert!(!updated.to_string().contains("provider-generated-secret"));
    assert_eq!(
        h.store
            .verifying_secrets(id, chrono::Utc::now())
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn provider_that_needs_its_secret_up_front_refuses_creation_without_one() {
    let h = Harness::new().await;
    let id = Uuid::new_v4();
    let (status, body) = h.put(id, &h.configure("github", 1)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "secret_required");
    assert!(h.store.integration(id).await.unwrap().is_none());
}
