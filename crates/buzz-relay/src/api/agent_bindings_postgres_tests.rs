//! Postgres-backed tests for `POST /agent-bindings` through the real router,
//! and for the kind:39010 receipt it writes.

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
    community, http_auth, make_group, req_event_ids, state,
};
use crate::handlers::ingest::ingest_event;
use crate::state::AppState;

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

/// A community with one group, on state whose replay set refuses a reused
/// proof.
struct Bindings {
    state: Arc<AppState>,
    tenant: TenantContext,
    group: Uuid,
}

impl Bindings {
    async fn new(owner: &Keys, members: &[&Keys], enabled: bool) -> Self {
        let mut state = Arc::try_unwrap(state().await).unwrap_or_else(|_| panic!("sole state"));
        state.nip98_replay = Arc::new(SeenOnce::default());
        Arc::make_mut(&mut state.config).agent_bindings = enabled;
        let state = Arc::new(state);
        let tenant = community(&state, "agent-bindings").await;
        let group = make_group(&state, &tenant, owner, members).await;
        Self {
            state,
            tenant,
            group,
        }
    }

    fn endpoint(&self) -> String {
        super::bridge::nip98_expected_url(&self.state.config.relay_url, &self.tenant, PATH)
    }

    fn address(&self) -> String {
        group_address(&self.state.relay_keypair.public_key(), self.group)
    }

    /// A kind:24246 bind request for `agent`, signed by `creator` `age_secs`
    /// ago.
    fn request(&self, creator: &Keys, agent: &Keys, age_secs: u64) -> Event {
        let created_at = nostr::Timestamp::now().as_secs() - age_secs;
        EventBuilder::new(Kind::Custom(24246), "")
            .tags([
                Tag::parse(["op", "bind"]).expect("op"),
                Tag::parse(["u", &self.endpoint()]).expect("u"),
                Tag::parse(["p", &agent.public_key().to_hex()]).expect("p"),
                Tag::parse(["a", &self.address()]).expect("a"),
                Tag::parse(["ref", "pending-1"]).expect("ref"),
            ])
            .custom_created_at(nostr::Timestamp::from(created_at))
            .sign_with_keys(creator)
            .expect("sign request")
    }

    async fn post(&self, host: &str, auth: String, body: &str) -> (StatusCode, Value) {
        let response = crate::router::build_router(self.state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(PATH)
                    .header(header::HOST, host)
                    .header(header::AUTHORIZATION, auth)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .expect("request"),
            )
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

    /// Submit `request` as `agent`, with a fresh NIP-98 proof over the body.
    async fn submit(&self, agent: &Keys, request: &Event) -> (StatusCode, Value) {
        let body = json!({ "request": request }).to_string();
        let auth = nip98(agent, &self.endpoint(), Some(body.as_bytes()));
        self.post(self.tenant.host(), auth, &body).await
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

/// The route is 404 until `BUZZ_AGENT_BINDINGS` turns it on. Then a group
/// member binds a fresh key over HTTP: 201 with the relay-signed
/// receipt, then 200 with the same receipt on a retry. The proof must be the
/// agent's, cover the body, be new, and name this host; the request must be
/// recent and signed by a member. Community members read the receipt by `#d`
/// and by `#a`, and nobody else may publish a kind:39010.
/// Mutation: drop the `agent_bindings` gate, the `require_payload` flag from
/// `verify_nip98_exempt_agent_binding`, or the replay check from
/// `authenticate` → RED.
#[tokio::test]
#[ignore = "requires Postgres"]
async fn a_member_binds_a_fresh_key_over_http() {
    let (owner, member, agent) = (Keys::generate(), Keys::generate(), Keys::generate());
    let off = Bindings::new(&owner, &[&member], false).await;
    let request = off.request(&member, &agent, 0);
    assert_eq!(off.submit(&agent, &request).await.0, StatusCode::NOT_FOUND);

    let bindings = Bindings::new(&owner, &[&member], true).await;
    let (state, tenant) = (&bindings.state, &bindings.tenant);
    let other = community(state, "agent-bindings-other").await;
    let request = bindings.request(&member, &agent, 0);
    let body = json!({ "request": &request }).to_string();
    let url = bindings.endpoint();

    let refused = [
        (tenant, nip98(&agent, &url, None), StatusCode::UNAUTHORIZED),
        (
            &other,
            nip98(&agent, &url, Some(body.as_bytes())),
            StatusCode::UNAUTHORIZED,
        ),
        (
            tenant,
            nip98(&owner, &url, Some(body.as_bytes())),
            StatusCode::BAD_REQUEST,
        ),
    ];
    for (host, auth, expected) in refused {
        let (status, json) = bindings.post(host.host(), auth, &body).await;
        assert_eq!(status, expected, "{json}");
    }
    let stale = bindings.request(&member, &agent, 301);
    assert_eq!(
        bindings.submit(&agent, &stale).await.0,
        StatusCode::BAD_REQUEST
    );
    let stranger = bindings.request(&Keys::generate(), &agent, 0);
    let (status, json) = bindings.submit(&agent, &stranger).await;
    assert_eq!(
        (status, json["error"].as_str()),
        (StatusCode::FORBIDDEN, Some("not_group_member"))
    );

    let auth = nip98(&agent, &url, Some(body.as_bytes()));
    let (status, created) = bindings.post(tenant.host(), auth.clone(), &body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["binding"]["state"], "active");
    assert_eq!(created["binding"]["ref"], "pending-1");
    assert_eq!(created["event"]["kind"], 39010);
    assert_eq!(
        created["event"]["pubkey"],
        state.relay_keypair.public_key().to_hex()
    );
    let (status, _) = bindings.post(tenant.host(), auth, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a replayed proof bound");

    let retry = bindings.request(&owner, &agent, 0);
    let (status, again) = bindings.submit(&agent, &retry).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again, created);

    let receipt = created["event"]["id"].as_str().expect("receipt id");
    for filter in [
        json!({"kinds": [39010], "#d": [agent.public_key().to_hex()]}),
        json!({"kinds": [39010], "#a": [bindings.address()]}),
    ] {
        assert_eq!(
            req_event_ids(state, tenant, &member, filter.clone()).await,
            vec![receipt.to_owned()],
            "{filter}"
        );
    }

    let forged = EventBuilder::new(Kind::Custom(39010), "")
        .tags([Tag::parse(["d", &agent.public_key().to_hex()]).expect("d")])
        .sign_with_keys(&agent)
        .expect("sign forged");
    let accepted = ingest_event(state, tenant, forged, http_auth(&agent))
        .await
        .is_ok_and(|result| result.accepted);
    assert!(!accepted, "a client published a kind:39010");
}
