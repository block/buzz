//! Postgres-backed tests for `POST /agent-bindings` through the real router,
//! and for the kind:39011 receipts it writes.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use base64::Engine as _;
use buzz_core::TenantContext;
use buzz_db::agent_binding::group_address;
use nostr::{Event, EventBuilder, Keys, Kind, Tag};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

use super::agent_bindings::PATH;
use crate::handlers::group_state_postgres_tests::{
    community, create_channel, edit_channel, http_auth, make_group, req_event_ids, state, test_conn,
};
use crate::handlers::ingest::{ingest_event, IngestError, BINDING_REQUEST_BODY_ONLY};
use crate::state::AppState;

const AUTH: &str = "authorization";
const AUTH_TAG: &str = "x-auth-tag";

/// Refuses an event id the second time it is claimed, as the Redis set does.
#[derive(Default)]
struct SeenOnce(Mutex<HashSet<nostr::EventId>>);

impl buzz_auth::Nip98ReplayGuard for SeenOnce {
    fn try_mark_in_scope<'a>(
        &'a self,
        _scope: &'a str,
        event_id: &'a nostr::EventId,
        _ttl_secs: u64,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<bool, buzz_auth::AuthError>> + Send + 'a>,
    > {
        let fresh = self.0.lock().expect("replay set").insert(*event_id);
        Box::pin(async move { Ok(fresh) })
    }
}

/// A community with one group made by `group_owner`, an agent owner, on
/// state whose replay set refuses a reused proof.
struct Bindings {
    state: Arc<AppState>,
    tenant: TenantContext,
    group_owner: Keys,
    owner: Keys,
    group: Uuid,
}

impl Bindings {
    async fn new(enabled: bool) -> Self {
        let mut state = Arc::try_unwrap(state().await).unwrap_or_else(|_| panic!("sole state"));
        state.nip98_replay = Arc::new(SeenOnce::default());
        // Real Redis for the shared API rate limit, which fails closed.
        let redis = std::env::var("REDIS_URL").unwrap_or("redis://127.0.0.1:6379".into());
        let limiter = buzz_pubsub::redis_connection(&redis).expect("redis pool");
        state.admission_rate_limiter =
            Arc::new(buzz_pubsub::rate_limiter::RedisRateLimiter::new(limiter));
        Arc::make_mut(&mut state.config).agent_bindings = enabled;
        let state = Arc::new(state);
        let tenant = community(&state, "agent-bindings").await;
        let group_owner = Keys::generate();
        let group = make_group(&state, &tenant, &group_owner, &[]).await;
        Self {
            state,
            tenant,
            group_owner,
            owner: Keys::generate(),
            group,
        }
    }

    fn endpoint(&self) -> String {
        super::bridge::nip98_expected_url(&self.state.config.relay_url, &self.tenant, PATH)
    }

    fn address(&self) -> String {
        group_address(&self.state.relay_keypair.public_key(), self.group)
    }

    /// A kind:24246 request for `agent` with `extra` tags, signed by `signer`.
    fn request(&self, signer: &Keys, agent: &Keys, extra: &[[&str; 2]]) -> Event {
        let mut tags = vec![
            Tag::parse(["u", &self.endpoint()]).expect("u"),
            Tag::parse(["p", &agent.public_key().to_hex()]).expect("p"),
            Tag::parse(["a", &self.address()]).expect("a"),
        ];
        tags.extend(extra.iter().map(|tag| Tag::parse(*tag).expect("tag")));
        EventBuilder::new(Kind::Custom(24246), "")
            .tags(tags)
            .sign_with_keys(signer)
            .expect("sign request")
    }

    /// The owner's request to bind `agent`'s `role`.
    fn bind_request(&self, agent: &Keys, role: &str) -> Event {
        let extra = [["op", "bind"], ["role", role], ["ref", "pending-1"]];
        self.request(&self.owner, agent, &extra)
    }

    /// The owner's request to retire the binding `binding` describes.
    fn retire_request(&self, agent: &Keys, binding: &Value) -> Event {
        let role = binding["role"].as_str().expect("role");
        let id = binding["binding_id"].as_str().expect("binding id");
        let extra = [["op", "retire"], ["role", role], ["binding", id]];
        self.request(&self.owner, agent, &extra)
    }

    /// The agent's NIP-OA `auth` tag, signed by the owner.
    fn auth_tag(&self, agent: &Keys) -> String {
        buzz_sdk::nip_oa::compute_auth_tag(&self.owner, &agent.public_key(), "").expect("auth tag")
    }

    /// POST `body` to the route on `host` with `headers`.
    async fn post(&self, host: &str, headers: &[(&str, &str)], body: &str) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri(PATH)
            .header(header::HOST, host)
            .header(header::CONTENT_TYPE, "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = crate::router::build_router(self.state.clone())
            .oneshot(request.body(Body::from(body.to_owned())).expect("request"))
            .await
            .expect("response");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Submit `request` with a fresh NIP-98 proof over the body by `prover`.
    async fn submit(&self, prover: &Keys, request: &Event) -> (StatusCode, Value) {
        let body = json!({ "request": request }).to_string();
        let auth = nip98(prover, &self.endpoint(), Some(body.as_bytes()));
        self.post(self.tenant.host(), &[(AUTH, &auth)], &body).await
    }

    /// An agent the owner enrolled: its first request carried the owner's
    /// NIP-OA tag, so the relay recorded the owner.
    async fn enrolled_agent(&self) -> Keys {
        let agent = Keys::generate();
        let body = json!({ "request": self.bind_request(&agent, "admin") }).to_string();
        let auth = nip98(&agent, &self.endpoint(), Some(body.as_bytes()));
        let tag = self.auth_tag(&agent);
        let headers = [(AUTH, auth.as_str()), (AUTH_TAG, tag.as_str())];
        let (status, json) = self.post(self.tenant.host(), &headers, &body).await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        agent
    }
}

/// A NIP-98 header for `url`, with a `payload` tag only when `payload` is set.
fn nip98(keys: &Keys, url: &str, payload: Option<&[u8]>) -> String {
    let mut tags = vec![
        Tag::parse(["u", url]).expect("u"),
        Tag::parse(["method", "POST"]).expect("method"),
    ];
    if let Some(body) = payload {
        tags.push(Tag::parse(["payload", &hex::encode(Sha256::digest(body))]).expect("payload"));
    }
    let event = EventBuilder::new(Kind::HttpAuth, "")
        .tags(tags)
        .sign_with_keys(keys)
        .expect("sign NIP-98");
    let json = serde_json::to_vec(&event).expect("NIP-98 JSON");
    format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(json)
    )
}

/// The route is 404 until `BUZZ_AGENT_BINDINGS` turns it on. Then the proof
/// must cover the body and name this host, and the request must name a role
/// and be signed by the agent's recorded owner.
/// Mutation: drop the `agent_bindings` gate, or bind on the request without
/// checking its signer is the recorded owner → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_bind_needs_the_agents_proof_and_its_owners_recent_request() {
    let agent = Keys::generate();
    let off = Bindings::new(false).await;
    let request = off.bind_request(&agent, "admin");
    assert_eq!(off.submit(&agent, &request).await.0, StatusCode::NOT_FOUND);

    let bindings = Bindings::new(true).await;
    let other = community(&bindings.state, "agent-bindings-other").await;
    let request = bindings.bind_request(&agent, "admin");
    let body = json!({ "request": &request }).to_string();
    let url = bindings.endpoint();
    let refused = [
        (
            &bindings.tenant,
            nip98(&agent, &url, None),
            StatusCode::UNAUTHORIZED,
        ),
        (
            &other,
            nip98(&agent, &url, Some(body.as_bytes())),
            StatusCode::UNAUTHORIZED,
        ),
        (
            &bindings.tenant,
            nip98(&bindings.owner, &url, Some(body.as_bytes())),
            StatusCode::BAD_REQUEST,
        ),
    ];
    for (host, auth, expected) in refused {
        let (status, json) = bindings.post(host.host(), &[(AUTH, &auth)], &body).await;
        assert_eq!(status, expected, "{json}");
    }
    let roleless = bindings.request(&bindings.owner, &agent, &[["op", "bind"]]);
    assert_eq!(
        bindings.submit(&agent, &roleless).await.0,
        StatusCode::BAD_REQUEST
    );

    let (status, json) = bindings.submit(&agent, &request).await;
    assert_eq!(
        (status, json["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_agent_owner")),
        "an agent with no recorded owner"
    );
    let enrolled = bindings.enrolled_agent().await;
    let stranger = Keys::generate();
    let foreign = bindings.request(&stranger, &enrolled, &[["op", "bind"], ["role", "use"]]);
    let (status, json) = bindings.submit(&enrolled, &foreign).await;
    assert_eq!(
        (status, json["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_agent_owner"))
    );
}

/// The owner enrolls the agent, then binds both roles over HTTP: 201 with a
/// relay-signed receipt per role, then 200 with the same receipt on a retry.
/// A reused proof is refused. Members read the receipts by `#p`, `#d` and
/// `#a`, and nobody else may publish a kind:39011.
/// Mutation: drop the replay check, or the role from the receipt address → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_owner_binds_both_roles_over_http() {
    let bindings = Bindings::new(true).await;
    let (state, tenant) = (&bindings.state, &bindings.tenant);
    let agent = Keys::generate();
    let body = json!({ "request": bindings.bind_request(&agent, "admin") }).to_string();
    let auth = nip98(&agent, &bindings.endpoint(), Some(body.as_bytes()));
    let tag = bindings.auth_tag(&agent);
    let headers = [(AUTH, auth.as_str()), (AUTH_TAG, tag.as_str())];
    let (status, admin) = bindings.post(tenant.host(), &headers, &body).await;
    assert_eq!(status, StatusCode::CREATED, "{admin}");
    assert_eq!(
        (
            &admin["binding"]["role"],
            &admin["binding"]["state"],
            &admin["binding"]["creator"],
            &admin["event"]["kind"],
            &admin["event"]["pubkey"],
        ),
        (
            &json!("admin"),
            &json!("active"),
            &json!(bindings.owner.public_key().to_hex()),
            &json!(39011),
            &json!(state.relay_keypair.public_key().to_hex()),
        )
    );
    let (status, _) = bindings.post(tenant.host(), &headers, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a replayed proof bound");

    let (status, again) = bindings
        .submit(&agent, &bindings.bind_request(&agent, "admin"))
        .await;
    assert_eq!((status, &again), (StatusCode::OK, &admin));
    let (status, used) = bindings
        .submit(&agent, &bindings.bind_request(&agent, "use"))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{used}");

    let agent_hex = agent.public_key().to_hex();
    let ids = |value: &Value| value["event"]["id"].as_str().expect("id").to_owned();
    let mut both = vec![ids(&admin), ids(&used)];
    both.sort();
    for (filter, expected) in [
        (json!({"kinds": [39011], "#p": [agent_hex]}), both.clone()),
        (json!({"kinds": [39011], "#a": [bindings.address()]}), both),
        (
            json!({"kinds": [39011], "#d": [format!("{agent_hex}:use")]}),
            vec![ids(&used)],
        ),
    ] {
        let mut read = req_event_ids(state, tenant, &bindings.group_owner, filter.clone()).await;
        read.sort();
        assert_eq!(read, expected, "{filter}");
    }

    let forged = EventBuilder::new(Kind::Custom(39011), "")
        .tags([Tag::parse(["d", &format!("{agent_hex}:admin")]).expect("d")])
        .sign_with_keys(&agent)
        .expect("sign forged");
    let accepted = ingest_event(state, tenant, forged, http_auth(&agent))
        .await
        .is_ok_and(|result| result.accepted);
    assert!(!accepted, "a client published a kind:39011");
}

/// The owner retires a binding by its id with its own proof: 200 and a
/// retired receipt, and the same on a retry. After the role is refilled, a
/// delayed retire of the old binding is 404, and the agent cannot retire.
/// Mutation: drop the retire branch of `check_request`, or the binding id
/// from `RetireRequest` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn the_owner_retires_a_binding_by_its_id() {
    let bindings = Bindings::new(true).await;
    let agent = bindings.enrolled_agent().await;
    let (_, bound) = bindings
        .submit(&agent, &bindings.bind_request(&agent, "admin"))
        .await;
    let retire = bindings.retire_request(&agent, &bound["binding"]);
    assert_eq!(
        bindings.submit(&agent, &retire).await.0,
        StatusCode::BAD_REQUEST,
        "a retire proven by the agent"
    );

    let (status, retired) = bindings.submit(&bindings.owner, &retire).await;
    assert_eq!(status, StatusCode::OK, "{retired}");
    assert_eq!(
        (
            &retired["binding"]["state"],
            &retired["binding"]["binding_id"]
        ),
        (&json!("retired"), &bound["binding"]["binding_id"])
    );
    let retry = bindings.retire_request(&agent, &bound["binding"]);
    assert_eq!(
        bindings.submit(&bindings.owner, &retry).await,
        (StatusCode::OK, retired)
    );

    let (status, refilled) = bindings
        .submit(&agent, &bindings.bind_request(&agent, "admin"))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{refilled}");
    let stale = bindings.retire_request(&agent, &bound["binding"]);
    let (status, json) = bindings.submit(&bindings.owner, &stale).await;
    assert_eq!(
        (status, json["error"].as_str()),
        (StatusCode::NOT_FOUND, Some("binding_not_found"))
    );
}

/// Archiving, restoring and deleting a group moves its grant, and the agent
/// keeps its live session throughout.
/// Mutation: close the agent's sessions in `publish_binding_changes` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_lapsed_grant_leaves_the_agent_connected() {
    use crate::state::CommunityConnectionControl;
    let bindings = Bindings::new(true).await;
    let (state, tenant) = (&bindings.state, &bindings.tenant);
    let agent = bindings.enrolled_agent().await;
    let control = CommunityConnectionControl::new(tokio_util::sync::CancellationToken::new());
    control.bind_pubkey(agent.public_key().to_bytes());
    let _guard =
        state
            .community_connections
            .register(Uuid::new_v4(), tenant.community(), control.clone());
    let d = format!("{}:admin", agent.public_key().to_hex());
    let state_of = || async {
        let filter = json!({"kinds": [39011], "#d": [d]});
        let ids = req_event_ids(state, tenant, &bindings.group_owner, filter).await;
        let id = nostr::EventId::from_hex(&ids[0]).expect("receipt id");
        let stored = state
            .db
            .get_event_by_id_for_event_write(
                buzz_db::Scope::Community(tenant.community()),
                id.as_bytes(),
            )
            .await
            .expect("read receipt")
            .expect("receipt");
        let tag = stored
            .event
            .tags
            .iter()
            .find(|t| t.kind().to_string() == "state");
        tag.and_then(|t| t.content()).map(str::to_owned)
    };

    let (owner, group) = (&bindings.group_owner, bindings.group);
    for (archived, expected) in [("true", "suspended"), ("false", "active")] {
        edit_channel(state, tenant, owner, group, &[&["archived", archived]])
            .await
            .expect("archive change");
        assert_eq!(state_of().await.as_deref(), Some(expected));
    }
    let delete = EventBuilder::new(Kind::Custom(9008), "")
        .tags([Tag::parse(["h", &group.to_string()]).expect("h")])
        .sign_with_keys(owner)
        .expect("sign delete");
    assert!(ingest_event(state, tenant, delete, http_auth(owner))
        .await
        .is_ok_and(|result| result.accepted));
    assert_eq!(state_of().await.as_deref(), Some("retired"));
    assert!(!control.cancellation_token().is_cancelled());
}

async fn invite(
    bindings: &Bindings,
    signer: &Keys,
    agent: &Keys,
    channel: Uuid,
) -> Result<crate::handlers::ingest::IngestResult, IngestError> {
    let event = EventBuilder::new(Kind::Custom(9000), "")
        .tags([
            Tag::parse(["h", &channel.to_string()]).expect("h"),
            Tag::parse(["p", &agent.public_key().to_hex()]).expect("p"),
        ])
        .sign_with_keys(signer)
        .expect("sign invite");
    ingest_event(&bindings.state, &bindings.tenant, event, http_auth(signer)).await
}

async fn restrict_invites(bindings: &Bindings, agent: &Keys) {
    bindings
        .state
        .db
        .set_channel_add_policy(
            buzz_db::Scope::Home(bindings.tenant.community()),
            agent.public_key().as_bytes(),
            "owner_only",
        )
        .await
        .expect("set invite policy");
}

async fn assert_invited(bindings: &Bindings, signer: &Keys, agent: &Keys, channel: Uuid) {
    let result = invite(bindings, signer, agent, channel)
        .await
        .expect("invite");
    assert!(result.accepted, "{}", result.message);
}

async fn connect_agent(
    bindings: &Bindings,
    agent: &Keys,
) -> (
    Arc<crate::connection::ConnectionState>,
    tokio::sync::mpsc::Receiver<axum::extract::ws::Message>,
) {
    use crate::connection::AuthState;
    let (conn, mut frames) = test_conn(&bindings.tenant, agent);
    let challenge = Uuid::new_v4().to_string();
    *conn.auth_state.lock().expect("auth state") = AuthState::Pending {
        challenge: challenge.clone(),
        started_at: std::time::Instant::now(),
    };
    let relay = crate::api::bridge::nip42_expected_relay_url(
        &bindings.state.config.relay_url,
        &bindings.tenant,
    );
    let tag: Vec<String> = serde_json::from_str(&bindings.auth_tag(agent)).expect("auth tag");
    let auth = EventBuilder::new(Kind::Authentication, "")
        .tags([
            Tag::parse(["challenge", &challenge]).expect("challenge"),
            Tag::parse(["relay", &relay]).expect("relay"),
            Tag::parse(tag).expect("owner tag"),
        ])
        .sign_with_keys(agent)
        .expect("sign AUTH");
    crate::handlers::auth::handle_auth(auth, conn.clone(), bindings.state.clone()).await;
    assert_ok(&mut frames);
    assert!(matches!(
        conn.auth_state_snapshot(),
        AuthState::Authenticated(ctx) if ctx.agent_owner_pubkey == Some(bindings.owner.public_key())
    ));
    (conn, frames)
}

fn assert_ok(frames: &mut tokio::sync::mpsc::Receiver<axum::extract::ws::Message>) {
    let axum::extract::ws::Message::Text(ok) = frames.try_recv().expect("relay response") else {
        panic!("expected an OK frame");
    };
    let result: Value = serde_json::from_str(&ok).expect("OK JSON");
    assert_eq!(result.get(2), Some(&json!(true)), "{result}");
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn both_roles_can_invite_and_only_the_archived_role_loses_authority() {
    let bindings = Bindings::new(true).await;
    let (state, tenant) = (&bindings.state, &bindings.tenant);
    let agent = bindings.enrolled_agent().await;
    restrict_invites(&bindings, &agent).await;
    let admin = &bindings.group_owner;
    let user = Keys::generate();
    let use_binding = Bindings {
        state: state.clone(),
        tenant: tenant.clone(),
        group_owner: user.clone(),
        owner: bindings.owner.clone(),
        group: make_group(state, tenant, &user, &[]).await,
    };
    let request = use_binding.bind_request(&agent, "use");
    assert_eq!(
        bindings.submit(&agent, &request).await.0,
        StatusCode::CREATED
    );

    let admin_channel = create_channel(state, tenant, admin, &[]).await;
    assert_invited(&bindings, admin, &agent, admin_channel).await;
    let use_channel = create_channel(state, tenant, &user, &[]).await;
    assert_invited(&bindings, &user, &agent, use_channel).await;

    let (conn, mut frames) = connect_agent(&bindings, &agent).await;
    let _guard = state.community_connections.register(
        conn.conn_id,
        tenant.community(),
        conn.community_control.clone(),
    );
    edit_channel(
        state,
        tenant,
        admin,
        bindings.group,
        &[&["archived", "true"]],
    )
    .await
    .expect("archive admin group");
    let next_channel = create_channel(state, tenant, &user, &[]).await;
    assert!(matches!(
        invite(&bindings, admin, &agent, next_channel).await,
        Err(IngestError::Rejected(reason)) if reason.contains("policy:owner_only")
    ));
    assert_invited(&bindings, &user, &agent, next_channel).await;

    let post = EventBuilder::new(Kind::Custom(9), "still connected")
        .tags([Tag::parse(["h", &admin_channel.to_string()]).expect("h")])
        .sign_with_keys(&agent)
        .expect("sign post");
    crate::handlers::event::handle_event(post, conn.clone(), state.clone()).await;
    assert_ok(&mut frames);
    assert!(!conn.cancel.is_cancelled());

    let owner_channel = create_channel(state, tenant, &bindings.owner, &[]).await;
    assert_invited(&bindings, &bindings.owner, &agent, owner_channel).await;
}

#[tokio::test]
#[ignore = "requires Postgres"]
async fn delegated_invites_still_require_the_destination_acl() {
    let bindings = Bindings::new(true).await;
    let (state, tenant) = (&bindings.state, &bindings.tenant);
    let agent = bindings.enrolled_agent().await;
    restrict_invites(&bindings, &agent).await;
    let delegate = &bindings.group_owner;
    let channel_owner = Keys::generate();
    let private =
        create_channel(state, tenant, &channel_owner, &[&["visibility", "private"]]).await;
    let refusal = invite(&bindings, delegate, &agent, private)
        .await
        .err()
        .expect("private channel refusal");
    assert!(matches!(refusal, IngestError::Rejected(_)), "{refusal:?}");

    let delegate_key = delegate.public_key().to_hex();
    let admin_adds = create_channel(
        state,
        tenant,
        &channel_owner,
        &[&["admin_adds", "true"], &["p", &delegate_key]],
    )
    .await;
    let refusal = invite(&bindings, delegate, &agent, admin_adds)
        .await
        .err()
        .expect("admin-only channel refusal");
    assert!(
        matches!(&refusal, IngestError::Rejected(reason) if reason.contains("only owners and admins")),
        "{refusal:?}"
    );
}

/// A kind:24246 is taken only as the `/agent-bindings` body: publishing it
/// as an event over WebSocket or HTTP is refused before it is stored or
/// fanned out, and the same request still binds through the route.
/// Mutation: drop the kind:24246 refusal from `handle_event` or from
/// `ingest_event` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_binding_request_is_refused_as_an_event() {
    let bindings = Bindings::new(true).await;
    let (state, tenant) = (&bindings.state, &bindings.tenant);
    let agent = bindings.enrolled_agent().await;
    let request = bindings.bind_request(&agent, "use");
    let owner = &bindings.owner;

    let (conn, mut frames) = test_conn(tenant, owner);
    crate::handlers::event::handle_event(request.clone(), conn, state.clone()).await;
    let axum::extract::ws::Message::Text(ok) = frames.try_recv().expect("OK frame") else {
        panic!("expected an OK frame");
    };
    let ok: Value = serde_json::from_str(&ok).expect("OK frame JSON");
    assert_eq!(
        ok,
        json!(["OK", request.id.to_hex(), false, BINDING_REQUEST_BODY_ONLY])
    );
    assert!(frames.try_recv().is_err(), "the request was sent back");

    let http = ingest_event(state, tenant, request.clone(), http_auth(owner))
        .await
        .err();
    assert!(
        matches!(&http, Some(IngestError::Rejected(m)) if m == BINDING_REQUEST_BODY_ONLY),
        "{http:?}"
    );
    let stored = state
        .db
        .get_event_by_id_for_event_write(
            buzz_db::Scope::Community(tenant.community()),
            request.id.as_bytes(),
        )
        .await
        .expect("read event");
    assert!(stored.is_none(), "the request was stored");

    assert_eq!(
        bindings.submit(&agent, &request).await.0,
        StatusCode::CREATED
    );
}
