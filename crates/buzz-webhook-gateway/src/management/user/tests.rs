use super::*;
use crate::signer::GatewayKeySigner;
use crate::{
    http::IntakeLimits,
    postgres::PostgresStore,
    secrets::{SecretKey, SecretKeyring},
    store::{MemoryStore, Store},
};
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use axum::{routing::post, Json};
use hmac::{Hmac, KeyInit, Mac};
use nostr::{EventBuilder, Keys, Tag};
use sha2::{Digest, Sha256};
use std::sync::RwLock;
use tower::ServiceExt;

fn signed_header(keys: &Keys, method: &str, url: &str, body: Option<&[u8]>) -> String {
    let mut tags = vec![
        Tag::parse(["u", url]).unwrap(),
        Tag::parse(["method", method]).unwrap(),
        Tag::parse(["nonce", &Uuid::new_v4().to_string()]).unwrap(),
    ];
    if let Some(body) = body {
        tags.push(Tag::parse(["payload", &hex::encode(Sha256::digest(body))]).unwrap());
    }
    let event = EventBuilder::new(Kind::HttpAuth, "")
        .tags(tags)
        .sign_with_keys(keys)
        .unwrap();
    format!("Nostr {}", STANDARD.encode(event.as_json()))
}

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
        intake: IntakeLimits {
            max_body_bytes: 1024,
            concurrency: 32,
            timeout: std::time::Duration::from_secs(10),
            timestamp_tolerance_seconds: 30,
        },
        rate_limit_per_minute: 100,
        now: chrono::Utc::now,
        draining: tokio_util::sync::CancellationToken::new(),
        public_scheme: RelayScheme::Https,
        public_host: Some(Arc::from("hooks.example.org")),
        provider_hosts: Default::default(),
    };
    let first = crate::router(state.clone());
    let second = crate::router(state);
    let create = "/v1/integrations";
    let mut config = serde_json::json!({"operation_id":Uuid::new_v4(),"revision":1,"source_agent":agent.public_key(),"delivery_mode":"channel_subscriptions","provider":"github","message_expr":"payload.message","secret":"example-test-secret"});
    let method = |path: &str| if path == create { "POST" } else { "PUT" };
    let send_to = |app: Router,
                   route: String,
                   host: &'static str,
                   header: String,
                   body: Vec<u8>| async move {
        let req = Request::builder()
            .method(method(&route))
            .uri(route)
            .header("host", host)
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
    let send = |app, route, header, body| send_to(app, route, "gateway.example.org", header, body);
    let auth = |key, path: &str, body: &[u8]| {
        signed_header(key, method(path), &format!("{origin}{path}"), Some(body))
    };
    let body = serde_json::to_vec(&config).unwrap();
    // A public owner cannot adopt a registration created by a trusted relay.
    let legacy_id = Uuid::new_v4();
    let legacy = Operation {
        operation_id: Uuid::new_v4(),
        integration_id: legacy_id,
        revision: 1,
        mutation: Mutation::CreateIntegration {
            registration: None,
            provider: Provider::Github,
            config: IntegrationConfig::default(),
            community_host: address.clone(),
        },
    };
    store.apply(legacy, chrono::Utc::now()).await.unwrap();
    let legacy_path = format!("/v1/integrations/{legacy_id}");
    let edit = serde_json::json!({
        "operation_id":Uuid::new_v4(), "revision":2, "message_expr":"payload.updated",
        "message_data_expr":"payload", "channel_expr":"payload.channel", "group_key_expr":"payload.id",
    });
    let edit_body = serde_json::to_vec(&edit).unwrap();
    assert_eq!(
        send(
            first.clone(),
            legacy_path.clone(),
            auth(&owner, &legacy_path, &edit_body),
            edit_body.clone()
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let mut no_secret = config.clone();
    no_secret.as_object_mut().unwrap().remove("secret");
    let incomplete = serde_json::to_vec(&no_secret).unwrap();
    assert_eq!(
        send(
            first.clone(),
            create.to_owned(),
            auth(&owner, create, &incomplete),
            incomplete
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    let proof = auth(&owner, create, &body);
    assert_eq!(
        send(
            first.clone(),
            create.to_owned(),
            auth(&stranger, create, &body),
            body.clone()
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let wrong_origin = signed_header(
        &owner,
        "POST",
        &format!("https://other.example.org{create}"),
        Some(&body),
    );
    assert_eq!(
        send(first.clone(), create.to_owned(), wrong_origin, body.clone())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(
            first.clone(),
            create.to_owned(),
            proof.clone(),
            b"{}".to_vec()
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let ((status, created), (retry_status, retry)) = tokio::join!(
        send(first.clone(), create.into(), proof.clone(), body.clone()),
        send(
            second.clone(),
            create.into(),
            auth(&owner, create, &body),
            body.clone()
        )
    );
    assert_eq!(retry_status, StatusCode::OK);
    assert_eq!(retry, created);
    let id = Uuid::parse_str(created["id"].as_str().unwrap()).unwrap();
    let path = format!("{create}/{id}");
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["has_secret"], true);
    let delivery_url = Url::parse(created["delivery_url"].as_str().unwrap()).unwrap();
    assert_eq!(
        delivery_url.as_str(),
        format!("https://hooks.example.org/v1/webhooks/{id}")
    );
    let delivery_body = br#"{"action":"opened","message":"hello"}"#;
    let mut mac = Hmac::<Sha256>::new_from_slice(b"example-test-secret").unwrap();
    mac.update(delivery_body);
    let signature = hex::encode(mac.finalize().into_bytes());
    for (host, expected) in [
        (address.as_str(), StatusCode::NOT_FOUND),
        (delivery_url.host_str().unwrap(), StatusCode::ACCEPTED),
    ] {
        let request = Request::post(delivery_url.path())
            .header("host", host)
            .header("x-github-delivery", "test-delivery")
            .header("x-github-event", "pull_request")
            .header("x-hub-signature-256", format!("sha256={signature}"))
            .body(Body::from(delivery_body.as_slice()))
            .unwrap();
        let response = first.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected);
    }
    assert!(!created.to_string().contains("example-test-secret"));
    assert_eq!(
        send(second.clone(), create.to_owned(), proof, body.clone())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(
            second.clone(),
            create.to_owned(),
            auth(&owner, create, &body),
            body.clone()
        )
        .await
        .1,
        created
    );
    let create_body = body.clone();
    // Old profiles can still carry a mode tag. The registration owns routing.
    profile.write().unwrap()[0] = profile_builder(&owner, &agent, "")
        .tag(nostr::Tag::hashtag("buzz:integration-source"))
        .tag(nostr::Tag::parse(["delivery_mode", "caller_selects_channel"]).unwrap())
        .sign_with_keys(&agent)
        .unwrap();
    assert_eq!(
        send(
            second.clone(),
            create.to_owned(),
            auth(&owner, create, &body),
            body.clone()
        )
        .await
        .1,
        created
    );
    for (field, value) in [
        ("provider", "pagerduty"),
        ("community_host", "other.example.org"),
        ("delivery_mode", "caller_selects_channel"),
        ("group_key_action", "update_message"),
        ("source_agent", &agent.public_key().to_hex()),
        ("secret", "example-secret"),
    ] {
        let mut invalid = edit.clone();
        invalid[field] = value.into();
        let bytes = serde_json::to_vec(&invalid).unwrap();
        let (status, refused) = send(
            first.clone(),
            path.clone(),
            auth(&owner, &path, &bytes),
            bytes,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
        assert_eq!(refused["error"], "invalid_request");
    }

    let other = format!("/v1/integrations/{}", Uuid::new_v4());
    assert_eq!(
        send(
            first.clone(),
            other.clone(),
            auth(&owner, &other, &edit_body),
            edit_body.clone()
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    config["operation_id"] = Uuid::new_v4().to_string().into();
    let body = serde_json::to_vec(&config).unwrap();
    let (status, duplicate) = send(
        first.clone(),
        create.into(),
        auth(&owner, create, &body),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(duplicate["error"], "registration_conflict");
    let secret_path = format!("{path}/secret");
    let secret_body = serde_json::to_vec(&serde_json::json!({
        "operation_id":Uuid::new_v4(), "revision":3, "secret":"rotated-secret"
    }))
    .unwrap();
    for (route, bytes) in [(&path, &edit_body), (&secret_path, &secret_body)] {
        assert_eq!(
            send(
                first.clone(),
                route.clone(),
                auth(&stranger, route, bytes),
                bytes.clone()
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        let header = signed_header(
            &owner,
            "PUT",
            &format!("https://other.example.org{route}"),
            Some(bytes),
        );
        assert_eq!(
            send_to(
                first.clone(),
                route.clone(),
                "other.example.org",
                header,
                bytes.clone()
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }
    let initial_secret = store
        .verifying_secrets(id, chrono::Utc::now())
        .await
        .unwrap();
    let body = edit_body;
    let (status, updated) = send(
        first.clone(),
        path.clone(),
        auth(&owner, &path, &body),
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    for field in [
        "channel_expr",
        "message_expr",
        "message_data_expr",
        "group_key_expr",
    ] {
        assert_eq!(updated[field], edit[field]);
    }
    assert_eq!(
        initial_secret,
        store
            .verifying_secrets(id, chrono::Utc::now())
            .await
            .unwrap()
    );
    let (status, rotated) = send(
        first.clone(),
        secret_path.clone(),
        auth(&owner, &secret_path, &secret_body),
        secret_body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_eq!(rotated["message_expr"], edit["message_expr"]);
    assert!(!rotated.to_string().contains("rotated-secret"));
    let current_secret = store
        .verifying_secrets(id, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(current_secret.len(), 1);
    assert_ne!(current_secret[0].id, initial_secret[0].id);
    for (route, bytes, result) in [
        (&path, &body, updated),
        (&secret_path, &secret_body, rotated),
    ] {
        assert_eq!(
            send(
                second.clone(),
                route.clone(),
                auth(&owner, route, bytes),
                bytes.clone()
            )
            .await,
            (StatusCode::OK, result)
        );
    }
    assert_eq!(
        current_secret,
        store
            .verifying_secrets(id, chrono::Utc::now())
            .await
            .unwrap()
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
    assert_eq!(
        send(
            second.clone(),
            secret_path.clone(),
            auth(&owner, &secret_path, &secret_body),
            secret_body
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(store.integration(id).await.unwrap().unwrap().revision, 3);
    // An edit verified against an owner the record no longer names is refused.
    let stale = Operation {
        operation_id: Uuid::new_v4(),
        integration_id: id,
        revision: 4,
        mutation: Mutation::ReplaceExpressions {
            binding: Some(OwnerEdit {
                verified: VerifiedOwner {
                    agent: agent.public_key(),
                    owner: owner.public_key(),
                },
                recorded: stranger.public_key(),
            }),
            expressions: Default::default(),
        },
    };
    assert!(matches!(
        store.apply(stale, chrono::Utc::now()).await.unwrap(),
        crate::store::ApplyOutcome::BindingConflict
    ));
    assert_eq!(store.integration(id).await.unwrap().unwrap().revision, 3);

    let management = |app: Router, key: &Keys, host: &str, method: &str, path: &str| {
        let proof = signed_header(key, method, &format!("https://{host}{path}"), Some(b""));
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
    let (status, revoked) = management(first.clone(), &owner, host, "GET", list_path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(revoked["integrations"], serde_json::json!([]));
    assert_eq!(
        management(first.clone(), &owner, host, "POST", &delete_path)
            .await
            .0,
        StatusCode::NOT_FOUND,
    );
    assert!(store.integration(id).await.unwrap().is_some());
    let restored = self::profile(&owner, &agent, "");
    // An ambiguous relay response is an availability error, never an empty page or a delete.
    *profile.write().unwrap() = vec![restored.clone(), restored.clone()];
    for (method, target) in [("GET", list_path), ("POST", delete_path.as_str())] {
        assert_eq!(
            management(first.clone(), &owner, host, method, target)
                .await
                .0,
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
    assert!(store.integration(id).await.unwrap().is_some());
    *profile.write().unwrap() = vec![restored];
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
                "settings": {
                    "revision": 3,
                    "config": store.integration(id).await.unwrap().unwrap().config,
                },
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
    assert_eq!(
        management(first.clone(), &owner, host, "POST", &delete_path).await,
        (StatusCode::OK, serde_json::json!({"deleted": true}))
    );
    assert_eq!(
        management(second.clone(), &owner, host, "POST", &delete_path)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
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
    assert_eq!(
        send(
            second.clone(),
            create.into(),
            auth(&owner, create, &create_body),
            create_body
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(second, path.clone(), auth(&owner, &path, &body), body)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    relay.abort();
}

#[tokio::test]
async fn owner_list_pages_by_encoded_size() {
    let source_agent = Keys::generate().public_key();
    let expression = Some("\t".repeat(crate::filter::MAX_EXPRESSION_BYTES));
    let entry = |id| OwnedIntegration {
        id: Uuid::from_u128(id),
        source_agent,
        provider: Provider::Internal,
        revision: 1,
        config: IntegrationConfig {
            expressions: IntegrationExpressions {
                channel_expr: expression.clone(),
                message_expr: expression.clone(),
                message_data_expr: expression.clone(),
                group_key_expr: expression.clone(),
                mentions_expr: expression.clone(),
                thread_key_expr: expression.clone(),
            },
            ..Default::default()
        },
    };
    let url = |id, _provider| format!("https://example.org/v1/webhooks/{id}");
    let page = owned_page(stream::iter([Ok(entry(1)), Ok(entry(2))]), false, url)
        .await
        .ok()
        .flatten()
        .unwrap();
    assert!(serde_json::to_vec(&page).unwrap().len() <= 64 * 1024);
    assert_eq!(page["integrations"].as_array().unwrap().len(), 1);
    assert_eq!(page["next"], Uuid::from_u128(1).to_string());
    let page = owned_page(stream::iter([Ok(entry(2))]), false, url)
        .await
        .ok()
        .flatten()
        .unwrap();
    assert_eq!(page["integrations"][0]["settings"]["revision"], 1);
    assert!(page["next"].is_null());
}

#[tokio::test]
async fn public_management_checks_ownership_and_replay() {
    exercise(Arc::new(MemoryStore::default())).await;
}

#[tokio::test]
#[ignore = "requires BUZZ_TEST_DATABASE_URL pointing to a scratch database"]
async fn public_management_postgres() {
    let pool = sqlx::PgPool::connect(&std::env::var("BUZZ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    PostgresStore::migrate_scratch(&pool).await.unwrap();
    exercise(Arc::new(PostgresStore::new(pool))).await;
}

const ORIGIN: &str = "https://gateway.example.org";

fn app_state(
    store: Arc<MemoryStore>,
    address: &str,
    shared: HashMap<String, SharedSources>,
) -> AppState {
    AppState {
        store,
        secrets: Arc::new(
            SecretKeyring::new(vec![SecretKey::new("test", &[5; 32]).unwrap()]).unwrap(),
        ),
        user_management: Some(Arc::new(
            UserManagement::new(
                HashMap::from([(ORIGIN.into(), address.to_owned())]),
                RelayScheme::Http,
                Arc::new(GatewayKeySigner::new(Keys::generate())),
            )
            .unwrap()
            .with_shared_sources(shared),
        )),
        intake: IntakeLimits {
            max_body_bytes: 1024,
            concurrency: 32,
            timeout: std::time::Duration::from_secs(10),
            timestamp_tolerance_seconds: 30,
        },
        rate_limit_per_minute: 100,
        now: chrono::Utc::now,
        draining: tokio_util::sync::CancellationToken::new(),
        public_scheme: RelayScheme::Https,
        public_host: None,
        provider_hosts: Default::default(),
    }
}

struct Harness {
    app: Router,
    store: Arc<MemoryStore>,
    address: String,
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
        Self::serving(owner, agent, profile, HashMap::new()).await
    }

    /// `caller` signs requests; the shared agent's profile names no owner.
    async fn shared(caller: Keys, agent: Keys, shared: SharedSources) -> Self {
        let profile = EventBuilder::new(Kind::Metadata, "{}")
            .tag(nostr::Tag::hashtag("buzz:integration-source"))
            .sign_with_keys(&agent)
            .unwrap();
        Self::serving(
            caller,
            agent,
            profile,
            HashMap::from([(String::new(), shared)]),
        )
        .await
    }

    async fn serving(
        owner: Keys,
        agent: Keys,
        profile: Event,
        mut shared: HashMap<String, SharedSources>,
    ) -> Self {
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = relay.local_addr().unwrap().to_string();
        // Shared sources are keyed by the relay host, which is only known now.
        if let Some(entry) = shared.remove("") {
            shared.insert(address.clone(), entry);
        }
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
        Self {
            app: crate::router(app_state(store.clone(), &address, shared)),
            store,
            address,
            owner,
            agent,
            relay,
        }
    }

    /// Restart the gateway on the same store and relay with a different shared-source setting.
    fn reconfigure(&mut self, shared: SharedSources) {
        let shared = HashMap::from([(self.address.clone(), shared)]);
        self.app = crate::router(app_state(self.store.clone(), &self.address, shared));
    }

    async fn save(
        &self,
        method: &str,
        path: &str,
        body: &serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        self.save_as(&self.owner, method, path, body).await
    }

    async fn save_as(
        &self,
        caller: &Keys,
        method: &str,
        path: &str,
        body: &serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let body = match body {
            serde_json::Value::Null => Vec::new(),
            body => serde_json::to_vec(body).unwrap(),
        };
        let header = signed_header(caller, method, &format!("{ORIGIN}{path}"), Some(&body));
        let request = Request::builder()
            .method(method)
            .uri(path)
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
async fn provider_discovery_requires_a_fresh_proof_on_a_management_origin() {
    let h = Harness::new().await;
    let path = "/v1/providers";
    let auth = signed_header(&h.owner, "GET", &format!("{ORIGIN}{path}"), Some(b""));
    let get = |host: &str, proof: &str| {
        let request = Request::get(path)
            .header("host", host)
            .header(AUTHORIZATION, proof)
            .body(Body::empty())
            .unwrap();
        h.app.clone().oneshot(request)
    };
    let host = "gateway.example.org";
    assert_eq!(
        get("unknown.example.org", &auth).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(host, "").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let response = get(host, &auth).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let providers = body["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 6);
    for (id, required) in [
        ("buildkite", false),
        ("github", true),
        ("launchdarkly", true),
        ("pagerduty", false),
        ("rootly", false),
        ("internal", false),
    ] {
        assert!(providers.contains(&serde_json::json!({
            "id": id, "secret_required_on_create": required
        })));
    }
    assert_eq!(
        get(host, &auth).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn delivery_urls_follow_provider_hosts() {
    for (provider, host) in [
        ("internal", "internal-hooks.example.org"),
        ("github", "hooks.example.org"),
    ] {
        let mut h = Harness::new().await;
        let mut state = app_state(h.store.clone(), &h.address, HashMap::new());
        state.public_host = Some(Arc::from("hooks.example.org"));
        state.provider_hosts = Arc::new(HashMap::from([(
            "internal".into(),
            "internal-hooks.example.org".into(),
        )]));
        h.app = crate::router(state);
        let mut config = h.configure(provider, 1);
        config["secret"] = "example-test-secret".into();
        let (status, created) = h.save("POST", "/v1/integrations", &config).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let expected = format!(
            "https://{host}/v1/webhooks/{}",
            created["id"].as_str().unwrap()
        );
        assert_eq!(created["delivery_url"], expected);
        let path = "/v1/integrations";
        let header = signed_header(&h.owner, "GET", &format!("{ORIGIN}{path}"), Some(b""));
        let request = Request::get(path)
            .header("host", "gateway.example.org")
            .header(AUTHORIZATION, header)
            .body(Body::empty())
            .unwrap();
        let response = h.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 65536).await.unwrap();
        let page: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(page["integrations"][0]["delivery_url"], expected);
    }
}

#[tokio::test]
async fn secret_can_be_added_after_creation_with_the_next_revision() {
    for provider in ["buildkite", "pagerduty", "rootly", "internal"] {
        check_deferred_secret(provider).await;
    }
}

async fn check_deferred_secret(provider: &str) {
    let h = Harness::new().await;
    let (status, created) = h
        .save("POST", "/v1/integrations", &h.configure(provider, 1))
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["provider"], provider);
    assert_eq!(created["has_secret"], false);
    let id = Uuid::parse_str(created["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        created["delivery_url"],
        format!(
            "https://{}/v1/webhooks/{id}",
            h.store
                .integration(id)
                .await
                .unwrap()
                .unwrap()
                .community_host
        )
    );

    let path = format!("/v1/integrations/{id}/secret");
    let with_secret = serde_json::json!({
        "operation_id": Uuid::new_v4(), "revision": 2, "secret": "provider-generated-secret"
    });
    let mut invalid = with_secret.clone();
    invalid["message_expr"] = "payload.unexpected".into();
    assert_eq!(
        h.save("PUT", &path, &invalid).await.0,
        StatusCode::BAD_REQUEST
    );
    let (status, updated) = h.save("PUT", &path, &with_secret).await;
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
async fn registration_rejects_combined_group_action() {
    let h = Harness::new().await;
    let mut config = h.configure("pagerduty", 1);
    config["group_key_expr"] = "payload.incident".into();
    config["group_key_action"] = "update_message_and_reply_in_thread".into();
    assert_eq!(
        h.save("POST", "/v1/integrations", &config).await.0,
        StatusCode::BAD_REQUEST
    );
    config["group_key_action"] = "update_message".into();
    assert_eq!(
        h.save("POST", "/v1/integrations", &config).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn mentions_and_thread_key_expressions_are_validated_and_echoed() {
    let h = Harness::new().await;
    let mut config = h.configure("pagerduty", 1);
    for (field, expression) in [
        ("mentions_expr", r#""@alice""#),
        ("mentions_expr", "payload.names =="),
        ("thread_key_expr", "1"),
        ("thread_key_expr", r#"["a"]"#),
    ] {
        let mut invalid = h.configure("pagerduty", 1);
        invalid[field] = expression.into();
        let (status, refused) = h.save("POST", "/v1/integrations", &invalid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {refused}");
        assert_eq!(refused["error"], "invalid_expression");
        assert_eq!(refused["field"], field);
    }

    config["mentions_expr"] = r#"payload.reviewers.map(r, "@" + r)"#.into();
    config["thread_key_expr"] = "string(payload.parent)".into();
    config["group_key_expr"] = "payload.id".into();
    config["group_key_action"] = "update_message".into();
    let (status, created) = h.save("POST", "/v1/integrations", &config).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["mentions_expr"], config["mentions_expr"]);
    assert_eq!(created["thread_key_expr"], config["thread_key_expr"]);

    let path = format!("/v1/integrations/{}", created["id"].as_str().unwrap());
    let edit = |revision: i64, fields: serde_json::Value| {
        let mut body = serde_json::json!({
            "operation_id": Uuid::new_v4(), "revision": revision, "message_expr": "payload.message",
        });
        body.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        body
    };

    // A client that predates both fields omits them, and they survive its edit.
    let omitted = edit(2, serde_json::json!({}));
    let (status, kept) = h.save("PUT", &path, &omitted).await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(kept["message_expr"], "payload.message");
    assert!(kept["group_key_expr"].is_null());
    assert_eq!(kept["mentions_expr"], config["mentions_expr"]);
    assert_eq!(kept["thread_key_expr"], config["thread_key_expr"]);

    // `null` is a different request, not a retry of the one that omitted it.
    let mut reused = omitted.clone();
    reused["mentions_expr"] = serde_json::Value::Null;
    let (status, refused) = h.save("PUT", &path, &reused).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"], "operation_conflict");

    // Each field is edited on its own.
    let mixed = edit(
        3,
        serde_json::json!({ "mentions_expr": "payload.owners", "thread_key_expr": null }),
    );
    let (status, updated) = h.save("PUT", &path, &mixed).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["mentions_expr"], "payload.owners");
    assert!(updated["thread_key_expr"].is_null());
    let (status, replayed) = h.save("PUT", &path, &mixed).await;
    assert_eq!((status, replayed), (StatusCode::OK, updated));

    let mixed = edit(
        4,
        serde_json::json!({ "mentions_expr": null, "thread_key_expr": "payload.parent" }),
    );
    let (status, updated) = h.save("PUT", &path, &mixed).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert!(updated["mentions_expr"].is_null());
    assert_eq!(updated["thread_key_expr"], "payload.parent");

    let invalid = edit(
        5,
        serde_json::json!({ "mentions_expr": "payload.names ==" }),
    );
    let (status, refused) = h.save("PUT", &path, &invalid).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["field"], "mentions_expr");
}

#[tokio::test]
async fn provider_that_needs_its_secret_up_front_refuses_creation_without_one() {
    for provider in ["github", "launchdarkly"] {
        let h = Harness::new().await;
        let mut config = h.configure(provider, 1);
        let (status, body) = h.save("POST", "/v1/integrations", &config).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "secret_required");
        let op = Uuid::parse_str(config["operation_id"].as_str().unwrap()).unwrap();
        assert!(h.store.applied_operation(op).await.unwrap().is_none());
        config["secret"] = "example-token".into();
        let (status, body) = h.save("POST", "/v1/integrations", &config).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["provider"], provider);
    }
}

#[tokio::test]
async fn owner_edits_validate_expressions_and_keep_the_delivery_mode() {
    let h = Harness::new().await;
    let mut config = h.configure("pagerduty", 1);
    config["delivery_mode"] = "caller_selects_channel".into();
    config["channel_expr"] = "payload.channel".into();
    let (status, created) = h.save("POST", "/v1/integrations", &config).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let path = format!("/v1/integrations/{}", created["id"].as_str().unwrap());
    let edit = serde_json::json!({ "operation_id": Uuid::new_v4(), "revision": 2 });
    let (status, refused) = h.save("PUT", &path, &edit).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(refused["field"], "channel_expr");

    for (field, expression) in [
        ("channel_expr", "1"),
        ("message_expr", "true"),
        ("message_data_expr", "payload.a =="),
        ("group_key_expr", r#"["a"]"#),
    ] {
        let mut invalid = edit.clone();
        invalid["channel_expr"] = "payload.channel".into();
        invalid[field] = expression.into();
        let (status, refused) = h.save("PUT", &path, &invalid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert_eq!(refused["error"], "invalid_expression");
        assert_eq!(refused["field"], field);
    }
    let mut valid = edit;
    valid["channel_expr"] = "payload.destination".into();
    let (status, updated) = h.save("PUT", &path, &valid).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["channel_expr"], "payload.destination");
    assert_eq!(updated["delivery_mode"], "caller_selects_channel");
}

#[tokio::test]
async fn listed_admin_manages_a_shared_agent_as_its_registered_owner() {
    let admin = Keys::generate();
    let other_admin = Keys::generate();
    let agent = Keys::generate();
    let shared = SharedSources {
        agents: [agent.public_key()].into(),
        admins: [admin.public_key(), other_admin.public_key()].into(),
    };
    let h = Harness::shared(admin.clone(), agent.clone(), shared.clone()).await;
    let (status, created) = h
        .save("POST", "/v1/integrations", &h.configure("pagerduty", 1))
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let id = Uuid::parse_str(created["id"].as_str().unwrap()).unwrap();
    let community = h
        .store
        .integration(id)
        .await
        .unwrap()
        .unwrap()
        .community_host;
    let bound = h
        .store
        .individual_binding(id, &community)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (bound.agent, bound.owner),
        (agent.public_key(), admin.public_key())
    );

    let path = format!("/v1/integrations/{id}");
    let edit = |revision: i64| {
        serde_json::json!({
            "operation_id": Uuid::new_v4(), "revision": revision, "message_expr": "payload.updated",
        })
    };
    let secret = serde_json::json!({
        "operation_id": Uuid::new_v4(), "revision": 2, "secret": "provider-generated-secret",
    });
    let none = serde_json::json!(null);
    // Another listed admin and an unlisted caller can neither see nor take it over.
    for caller in [&other_admin, &Keys::generate()] {
        assert_eq!(
            h.save_as(caller, "PUT", &path, &edit(2)).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            h.save_as(caller, "PUT", &format!("{path}/secret"), &secret)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            h.save_as(caller, "POST", &format!("{path}/delete"), &none)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let (status, page) = h.save_as(caller, "GET", "/v1/integrations", &none).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["integrations"], serde_json::json!([]));
    }
    let bound = h
        .store
        .individual_binding(id, &community)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bound.owner, admin.public_key());

    let (status, page) = h.save("GET", "/v1/integrations", &none).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["integrations"][0]["id"], id.to_string());
    let (status, updated) = h.save("PUT", &path, &edit(2)).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let (status, deleted) = h.save("POST", &format!("{path}/delete"), &none).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");

    // An agent or community the setting doesn't list is refused.
    let other_agent = SharedSources {
        agents: [Keys::generate().public_key()].into(),
        admins: [admin.public_key()].into(),
    };
    let unlisted = Harness::shared(admin.clone(), agent.clone(), other_agent).await;
    let profile = EventBuilder::new(Kind::Metadata, "{}")
        .tag(nostr::Tag::hashtag("buzz:integration-source"))
        .sign_with_keys(&agent)
        .unwrap();
    let elsewhere = Harness::serving(
        admin,
        agent,
        profile,
        HashMap::from([("other.example.org".to_owned(), shared)]),
    )
    .await;
    for h in [unlisted, elsewhere] {
        let (status, refused) = h
            .save("POST", "/v1/integrations", &h.configure("pagerduty", 1))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    }
}

fn edit_body(revision: i64) -> serde_json::Value {
    serde_json::json!({
        "operation_id": Uuid::new_v4(), "revision": revision, "message_expr": "payload.updated",
    })
}

#[tokio::test]
async fn listed_admin_takes_over_a_removed_admins_shared_registration() {
    let removed = Keys::generate();
    let admin = Keys::generate();
    let agent = Keys::generate();
    let listed = |admins: &[&Keys]| SharedSources {
        agents: [agent.public_key()].into(),
        admins: admins.iter().map(|keys| keys.public_key()).collect(),
    };
    let none = serde_json::json!(null);
    // The remaining admin can edit and then delete, or delete straight away.
    for edit_first in [true, false] {
        let mut h =
            Harness::shared(removed.clone(), agent.clone(), listed(&[&removed, &admin])).await;
        let (status, created) = h
            .save("POST", "/v1/integrations", &h.configure("pagerduty", 1))
            .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let id = Uuid::parse_str(created["id"].as_str().unwrap()).unwrap();
        let path = format!("/v1/integrations/{id}");
        h.reconfigure(listed(&[&admin]));

        assert_eq!(
            h.save("PUT", &path, &edit_body(2)).await.0,
            StatusCode::FORBIDDEN
        );
        if edit_first {
            let (status, updated) = h.save_as(&admin, "PUT", &path, &edit_body(2)).await;
            assert_eq!(status, StatusCode::OK, "{updated}");
            let (status, page) = h.save_as(&admin, "GET", "/v1/integrations", &none).await;
            assert_eq!(status, StatusCode::OK, "{page}");
            assert_eq!(page["integrations"][0]["id"], id.to_string());
        }
        let (status, deleted) = h
            .save_as(&admin, "POST", &format!("{path}/delete"), &none)
            .await;
        assert_eq!(status, StatusCode::OK, "{deleted}");
        assert!(h.store.integration(id).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn agents_nip_oa_owner_wins_over_a_listed_admin() {
    let admin = Keys::generate();
    let person = Keys::generate();
    let agent = Keys::generate();
    let shared = SharedSources {
        agents: [agent.public_key()].into(),
        admins: [admin.public_key()].into(),
    };
    // The profile's auth tag names someone other than the caller, so the shared
    // branch decides whether the admin may register it.
    let h = Harness::serving(
        admin.clone(),
        agent.clone(),
        profile(&person, &agent, ""),
        HashMap::from([(String::new(), shared)]),
    )
    .await;
    let (status, created) = h
        .save("POST", "/v1/integrations", &h.configure("pagerduty", 1))
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let id = Uuid::parse_str(created["id"].as_str().unwrap()).unwrap();
    let path = format!("/v1/integrations/{id}");

    let (status, updated) = h.save_as(&person, "PUT", &path, &edit_body(2)).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let community = h
        .store
        .integration(id)
        .await
        .unwrap()
        .unwrap()
        .community_host;
    let bound = h.store.individual_binding(id, &community).await.unwrap();
    assert_eq!(bound.unwrap().owner, person.public_key());
    // The admin can't take it back while the profile still names that owner.
    assert_eq!(
        h.save("PUT", &path, &edit_body(3)).await.0,
        StatusCode::FORBIDDEN
    );
    let none = serde_json::json!(null);
    assert_eq!(
        h.save("POST", &format!("{path}/delete"), &none).await.0,
        StatusCode::NOT_FOUND
    );
}
