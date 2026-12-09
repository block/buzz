use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use buzz_auth::{NipFiMode, SubjectClassContract, TokenClass};
use buzz_core::TenantContext;
use futures_util::{SinkExt, StreamExt};
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{timeout, Duration};
use tokio_tungstenite::{
    connect_async, tungstenite::client::IntoClientRequest, tungstenite::Message, MaybeTlsStream,
    WebSocketStream,
};
use tower::ServiceExt;
use uuid::Uuid;

use super::agent_bindings_postgres_tests::{nip98, Bindings};
use crate::handlers::group_state_postgres_tests::{community, create_channel};
use crate::nip_fi_core::test_support::{
    any_host, assertion_signing_key, assertion_verifier, sign_assertion, TEST_COMMUNITY_URI,
    TEST_ISSUER, TEST_KID,
};
use crate::state::AppState;

const SUBJECT: &str = "spiffe://staging.example.org/release-helper";
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

static ATTESTER: std::sync::LazyLock<Keys> = std::sync::LazyLock::new(Keys::generate);

fn oa_tag(signer: &Keys, agent: &Keys) -> String {
    buzz_sdk::nip_oa::compute_auth_tag(signer, &agent.public_key(), "").unwrap()
}

fn relay(base: &Arc<AppState>, enabled: bool, token_class: TokenClass) -> Arc<AppState> {
    let mut state = (**base).clone();
    let config = Arc::make_mut(&mut state.config);
    config.agent_binding_protection = true;
    config.agent_bindings = enabled;
    config.group_agent_admission = enabled;
    config.group_agent_attester = Some(ATTESTER.public_key());
    config.require_relay_membership = false;
    config.nip_fi.mode = NipFiMode::Enforce;
    config.nip_fi.max_connection_lifetime_secs = 3600;
    config.nip_fi.communities = any_host(TEST_COMMUNITY_URI);
    let redis_url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".into());
    let redis = buzz_pubsub::redis_connection(&redis_url).expect("test Redis");
    state.admission_rate_limiter =
        Arc::new(buzz_pubsub::rate_limiter::RedisRateLimiter::new(redis));
    state.nip_fi_verifier = Some(Arc::new(assertion_verifier(token_class)));
    state.nip_fi_deny_map = Some(Arc::new(buzz_auth::NipFiDenyMap::new(100, vec![])));
    Arc::new(state)
}

fn workload_class() -> TokenClass {
    TokenClass::AccessTokenAtJwt {
        subject_class: SubjectClassContract::client_subjects_only(
            "sub_type".into(),
            vec!["workload".into()],
        )
        .unwrap(),
    }
}

fn workload(keys: &Keys, subject: &str) -> String {
    use jsonwebtoken::{Algorithm, Header};
    let now = chrono::Utc::now().timestamp();
    let claims = json!({
        "iss": TEST_ISSUER,
        "aud": TEST_COMMUNITY_URI,
        "iat": now,
        "exp": now + 600,
        "sub": subject,
        "nostr_pubkey": keys.public_key().to_hex(),
        "client_id": "test-client",
        "sub_type": "workload",
    });
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(TEST_KID.to_owned());
    header.typ = Some("at+jwt".into());
    jsonwebtoken::encode(&header, &claims, &assertion_signing_key().0).unwrap()
}

struct SignedRelay<'a> {
    state: &'a Arc<AppState>,
    tenant: &'a TenantContext,
    key: &'a Keys,
    token: &'a str,
    oa_tag: Option<String>,
}

impl<'a> SignedRelay<'a> {
    fn new(
        state: &'a Arc<AppState>,
        tenant: &'a TenantContext,
        key: &'a Keys,
        token: &'a str,
    ) -> Self {
        Self {
            state,
            tenant,
            key,
            token,
            oa_tag: Some(oa_tag(&ATTESTER, key)),
        }
    }

    fn with_oa_tag(&self, oa_tag: Option<String>) -> Self {
        Self { oa_tag, ..*self }
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let body = body.to_string();
        let url =
            super::bridge::nip98_expected_url(&self.state.config.relay_url, self.tenant, path);
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header("host", self.tenant.host())
            .header(
                "authorization",
                nip98(self.key, &url, Some(body.as_bytes())),
            )
            .header("content-type", "application/json")
            .header("nostr-federated-identity", format!("Bearer {}", self.token));
        let request = match &self.oa_tag {
            Some(tag) => request.header("x-auth-tag", tag),
            None => request,
        };
        let reply = crate::router::build_router(self.state.clone())
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = reply.status();
        let body = to_bytes(reply.into_body(), 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn query(&self) -> StatusCode {
        self.post("/query", json!([{"kinds": [0]}])).await.0
    }

    async fn publish(&self, event: &Event) {
        let (status, response) = self.post("/events", json!(event)).await;
        assert!(
            status.is_success() && response["accepted"] == true,
            "{status} {response}"
        );
    }

    async fn refuse(&self, event: &Event) {
        let (status, response) = self.post("/events", json!(event)).await;
        assert!(
            !status.is_success() || response["accepted"] == false,
            "{status} {response}"
        );
    }

    async fn socket(&self) -> (Socket, Value) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = crate::router::build_router(self.state.clone())
            .into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut request = format!("ws://{address}/").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("host", self.tenant.host().parse().unwrap());
        request.headers_mut().insert(
            "nostr-federated-identity",
            format!("Bearer {}", self.token).parse().unwrap(),
        );
        let (mut socket, _) = timeout(Duration::from_secs(5), connect_async(request))
            .await
            .unwrap()
            .unwrap();
        let challenge = frame(&mut socket).await;
        assert_eq!(challenge[0], "AUTH");
        let relay =
            super::bridge::nip42_expected_relay_url(&self.state.config.relay_url, self.tenant);
        let tags = self
            .oa_tag
            .iter()
            .map(|tag| Tag::parse(serde_json::from_str::<Vec<String>>(tag).unwrap()).unwrap());
        let proof = EventBuilder::auth(challenge[1].as_str().unwrap(), relay.parse().unwrap())
            .tags(tags)
            .sign_with_keys(self.key)
            .unwrap();
        socket
            .send(Message::Text(json!(["AUTH", proof]).to_string().into()))
            .await
            .unwrap();
        let answer = frame(&mut socket).await;
        (socket, answer)
    }
}

async fn bind(bindings: &Bindings, owner: &Keys, agent: &Keys) {
    let result = bindings
        .submit(agent, &bindings.request(owner, agent, 0))
        .await;
    assert_eq!(result.0, StatusCode::CREATED, "{result:?}");
}

async fn frame(socket: &mut Socket) -> Value {
    timeout(Duration::from_secs(5), async {
        while let Some(message) = socket.next().await {
            if let Message::Text(text) = message.unwrap() {
                return serde_json::from_str(&text).unwrap();
            }
        }
        panic!("socket closed before reply");
    })
    .await
    .expect("relay reply within deadline")
}

fn channel_event(key: &Keys, kind: u16, channel: Uuid, tags: &[&[&str]]) -> Event {
    let content = if kind == 9 {
        "group admission test"
    } else {
        ""
    };
    EventBuilder::new(Kind::Custom(kind), content)
        .tags(
            std::iter::once(Tag::parse(["h", &channel.to_string()]).unwrap()).chain(
                tags.iter()
                    .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
            ),
        )
        .sign_with_keys(key)
        .unwrap()
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn workload_admission_uses_the_current_binding_in_the_request_community() {
    let (owner, agent) = (Keys::generate(), Keys::generate());
    let bindings = Bindings::new(&owner, &[], true).await;
    let tenant = &bindings.tenant;
    let state = relay(&bindings.state, true, workload_class());
    let token = workload(&agent, SUBJECT);
    let client = SignedRelay::new(&state, tenant, &agent, &token);
    assert_eq!(client.query().await, StatusCode::FORBIDDEN);

    bind(&bindings, &owner, &agent).await;
    assert_eq!(client.query().await, StatusCode::OK);
    let legacy = state
        .db
        .claim_relay_membership_with_owner(
            buzz_db::Scope::Home(tenant.community()),
            &agent.public_key().to_hex(),
            "member",
            None,
            None,
            &state.relay_keypair,
        )
        .await;
    assert!(matches!(legacy, Err(buzz_db::DbError::AgentKeyGroupBound)));
    let other = community(&state, "other-group-admission").await;
    assert_eq!(
        SignedRelay::new(&state, &other, &agent, &token)
            .query()
            .await,
        StatusCode::FORBIDDEN
    );

    sqlx::query("UPDATE agent_group_bindings SET workload_subject = $2 WHERE community_id = $1")
        .bind(tenant.community().as_uuid())
        .bind(SUBJECT)
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_eq!(client.query().await, StatusCode::OK);
    let mismatched = workload(&agent, "spiffe://staging.example.org/other");
    assert_eq!(
        SignedRelay::new(&state, tenant, &agent, &mismatched)
            .query()
            .await,
        StatusCode::FORBIDDEN
    );

    let human_token = sign_assertion("nip-fi+jwt", &agent.public_key().to_hex(), None);
    let human_relay = relay(&bindings.state, true, TokenClass::DedicatedNipFi);
    assert_eq!(
        SignedRelay::new(&human_relay, tenant, &agent, &human_token)
            .query()
            .await,
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE agent_group_bindings SET state = 'retired' WHERE community_id = $1")
        .bind(tenant.community().as_uuid())
        .execute(state.db.pool())
        .await
        .unwrap();
    assert_eq!(client.query().await, StatusCode::FORBIDDEN);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_group_agent_needs_the_attester_tag_and_gains_no_owner() {
    let (owner, agent) = (Keys::generate(), Keys::generate());
    let bindings = Bindings::new(&owner, &[], true).await;
    bind(&bindings, &owner, &agent).await;
    let tenant = &bindings.tenant;
    let state = relay(&bindings.state, true, workload_class());
    let token = workload(&agent, SUBJECT);
    let client = SignedRelay::new(&state, tenant, &agent, &token);

    for tag in [None, Some(oa_tag(&owner, &agent))] {
        assert_eq!(
            client.with_oa_tag(tag.clone()).query().await,
            StatusCode::FORBIDDEN
        );
        let (_, denied) = client.with_oa_tag(tag).socket().await;
        assert_eq!(denied[0], "NOTICE", "{denied}");
    }

    assert_eq!(client.query().await, StatusCode::OK);
    let (_, admitted) = client.socket().await;
    assert_eq!(admitted[2], true, "{admitted}");
    let policy = state
        .db
        .get_agent_channel_policy(
            buzz_db::Scope::Home(tenant.community()),
            agent.public_key().as_bytes(),
        )
        .await
        .unwrap();
    assert_eq!(policy.and_then(|(_, stored_owner)| stored_owner), None);
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn ordinary_http_and_websocket_admission_skip_the_binding_store_by_default() {
    let options = sqlx::postgres::PgPoolOptions::new().after_connect(|conn, _| {
        Box::pin(async move {
            // Shadow only the binding table so the existing admission reads still work.
            sqlx::query("CREATE TEMP TABLE agent_group_bindings ()")
                .execute(conn)
                .await?;
            Ok(())
        })
    });
    let key = Keys::generate();
    let bindings = Bindings::new(&key, &[], false).await;
    let tenant = &bindings.tenant;
    let mut state = relay(&bindings.state, false, TokenClass::DedicatedNipFi);
    let state_mut = Arc::make_mut(&mut state);
    Arc::make_mut(&mut state_mut.config).agent_binding_protection = false;
    state_mut.db = buzz_db::Db::from_pool(
        options
            .connect_lazy(&crate::test_support::database_url())
            .unwrap(),
    );
    let token = sign_assertion("nip-fi+jwt", &key.public_key().to_hex(), None);
    assert_eq!(
        SignedRelay::new(&state, tenant, &key, &token).query().await,
        StatusCode::OK
    );
    let (_, admitted) = SignedRelay::new(&state, tenant, &key, &token)
        .socket()
        .await;
    assert_eq!(admitted[2], true, "{admitted}");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn startup_rejects_unprotected_bindings_in_every_state() {
    let (owner, agent) = (Keys::generate(), Keys::generate());
    let bindings = Bindings::new(&owner, &[], true).await;
    let mut config = (*bindings.state.config).clone();
    config.agent_bindings = false;
    config.agent_binding_protection = false;
    let db = &bindings.state.db;
    config.validate_agent_binding_protection(db).await.unwrap();

    bind(&bindings, &owner, &agent).await;
    for state in ["active", "suspended", "retired"] {
        sqlx::query("UPDATE agent_group_bindings SET state = $2 WHERE community_id = $1")
            .bind(bindings.tenant.community().as_uuid())
            .bind(state)
            .execute(db.pool())
            .await
            .unwrap();
        let error = config
            .validate_agent_binding_protection(db)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("existing agent group bindings"),
            "{state}: {error}"
        );
    }

    config.agent_binding_protection = true;
    config.validate_agent_binding_protection(db).await.unwrap();
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn rollback_refuses_a_previously_bound_key_on_http_and_websocket() {
    let (owner, agent) = (Keys::generate(), Keys::generate());
    let bindings = Bindings::new(&owner, &[], true).await;
    bind(&bindings, &owner, &agent).await;
    let tenant = &bindings.tenant;
    let token = workload(&agent, SUBJECT);
    let enabled = relay(&bindings.state, true, workload_class());
    assert_eq!(
        SignedRelay::new(&enabled, tenant, &agent, &token)
            .query()
            .await,
        StatusCode::OK
    );

    let replica = crate::handlers::group_state_postgres_tests::state().await;
    let mut disabled = relay(&replica, false, workload_class());
    assert_eq!(
        SignedRelay::new(&disabled, tenant, &agent, &token)
            .query()
            .await,
        StatusCode::FORBIDDEN
    );
    let (_, denied) = SignedRelay::new(&disabled, tenant, &agent, &token)
        .socket()
        .await;
    assert_eq!(denied[0], "NOTICE", "{denied}");

    Arc::make_mut(&mut Arc::make_mut(&mut disabled).config)
        .nip_fi
        .mode = NipFiMode::Off;
    assert_eq!(
        SignedRelay::new(&disabled, tenant, &agent, &token)
            .query()
            .await,
        StatusCode::FORBIDDEN
    );
    let (_, denied) = SignedRelay::new(&disabled, tenant, &agent, &token)
        .socket()
        .await;
    assert_eq!(denied[0], "OK", "{denied}");
    assert_eq!(denied[2], false, "{denied}");
    assert_eq!(denied[3], crate::group_agent_admission::REFUSAL, "{denied}");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn suspension_closes_existing_socket_and_refuses_the_same_assertion() {
    let (owner, agent) = (Keys::generate(), Keys::generate());
    let bindings = Bindings::new(&owner, &[], true).await;
    bind(&bindings, &owner, &agent).await;
    let tenant = &bindings.tenant;
    let state = relay(&bindings.state, true, workload_class());
    let token = workload(&agent, SUBJECT);
    let (mut connected, answer) = SignedRelay::new(&state, tenant, &agent, &token)
        .socket()
        .await;
    assert_eq!(answer[2], true, "{answer}");

    let human_relay = relay(&state, true, TokenClass::DedicatedNipFi);
    let owner_token = sign_assertion("nip-fi+jwt", &owner.public_key().to_hex(), None);
    let archive = channel_event(&owner, 9002, bindings.group, &[&["archived", "true"]]);
    SignedRelay::new(&human_relay, tenant, &owner, &owner_token)
        .publish(&archive)
        .await;

    timeout(Duration::from_secs(5), async {
        while let Some(Ok(message)) = connected.next().await {
            if message.is_close() {
                return;
            }
        }
    })
    .await
    .expect("suspension closed the session");
    assert_eq!(
        SignedRelay::new(&state, tenant, &agent, &token)
            .query()
            .await,
        StatusCode::FORBIDDEN
    );
    let (_, denied) = SignedRelay::new(&state, tenant, &agent, &token)
        .socket()
        .await;
    assert_eq!(denied[0], "NOTICE", "{denied}");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn group_agent_needs_an_explicit_invite_to_post_in_an_open_channel() {
    let (owner, agent, stranger) = (Keys::generate(), Keys::generate(), Keys::generate());
    let bindings = Bindings::new(&owner, &[], true).await;
    bind(&bindings, &owner, &agent).await;
    let tenant = &bindings.tenant;
    let channel = create_channel(&bindings.state, tenant, &owner, &[&["visibility", "open"]]).await;
    let stranger_channel = create_channel(
        &bindings.state,
        tenant,
        &stranger,
        &[&["visibility", "open"]],
    )
    .await;
    let state = relay(&bindings.state, true, workload_class());
    let token = workload(&agent, SUBJECT);
    let join = channel_event(&agent, 9021, channel, &[]);
    SignedRelay::new(&state, tenant, &agent, &token)
        .refuse(&join)
        .await;
    let note = channel_event(&agent, 9, channel, &[]);
    SignedRelay::new(&state, tenant, &agent, &token)
        .refuse(&note)
        .await;
    let agent_hex = agent.public_key().to_hex();
    let self_invite = channel_event(&agent, 9000, channel, &[&["p", &agent_hex]]);
    SignedRelay::new(&state, tenant, &agent, &token)
        .refuse(&self_invite)
        .await;

    let human_relay = relay(&state, true, TokenClass::DedicatedNipFi);
    let stranger_token = sign_assertion("nip-fi+jwt", &stranger.public_key().to_hex(), None);
    let forbidden_invite = channel_event(&stranger, 9000, stranger_channel, &[&["p", &agent_hex]]);
    SignedRelay::new(&human_relay, tenant, &stranger, &stranger_token)
        .refuse(&forbidden_invite)
        .await;
    let owner_token = sign_assertion("nip-fi+jwt", &owner.public_key().to_hex(), None);
    let invite = channel_event(&owner, 9000, channel, &[&["p", &agent_hex]]);
    SignedRelay::new(&human_relay, tenant, &owner, &owner_token)
        .publish(&invite)
        .await;
    SignedRelay::new(&state, tenant, &agent, &token)
        .publish(&note)
        .await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_pilot_flag_preserves_human_and_personal_agent_admission() {
    let (human, agent) = (Keys::generate(), Keys::generate());
    let bindings = Bindings::new(&human, &[], true).await;
    let tenant = &bindings.tenant;
    let human_token = sign_assertion("nip-fi+jwt", &human.public_key().to_hex(), None);
    let agent_token = sign_assertion(
        "nip-fi-agent+jwt",
        &agent.public_key().to_hex(),
        Some(json!(human.public_key().to_hex())),
    );
    for enabled in [false, true] {
        let state = relay(&bindings.state, enabled, TokenClass::DedicatedNipFi);
        for (key, token) in [(&human, &human_token), (&agent, &agent_token)] {
            assert_eq!(
                SignedRelay::new(&state, tenant, key, token).query().await,
                StatusCode::OK
            );
            let (_, answer) = SignedRelay::new(&state, tenant, key, token).socket().await;
            assert_eq!(answer[2], true, "{answer}");
        }
    }
}
