//! Postgres-backed tests for agent observer frames (kind 24200, NIP-AO): an
//! owner's REQ may name the agents it owns, and frames posted over HTTP
//! `POST /events` with NIP-98 reach live subscribers without being stored.

use std::sync::Arc;

use axum::extract::ws::Message;
use base64::Engine;
use buzz_core::kind::KIND_AGENT_OBSERVER_FRAME;
use buzz_core::observer::{
    encrypt_observer_payload, OBSERVER_AGENT_TAG, OBSERVER_FRAME_CONTROL, OBSERVER_FRAME_TAG,
    OBSERVER_FRAME_TELEMETRY,
};
use buzz_core::TenantContext;
use buzz_db::Scope;
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

use super::group_state_postgres_tests::test_conn;
use crate::state::AppState;

struct Fixture {
    state: Arc<AppState>,
    tenant: TenantContext,
    host: String,
    /// A relay member who owns `agent`.
    owner: Keys,
    /// Not a relay member; admitted over HTTP through the owner's NIP-OA
    /// credential, as a device running the agent is.
    agent: Keys,
}

impl Fixture {
    async fn new() -> Self {
        let base = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("Postgres and Redis");
        let mut state = (*base).clone();
        let config = Arc::make_mut(&mut state.config);
        config.require_relay_membership = true;
        config.allow_nip_oa_auth = true;
        let state = Arc::new(state);
        let host = format!("observer-{}.local", Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("community")
            .id;
        let tenant = TenantContext::resolved(community, &host);
        let (owner, agent) = (Keys::generate(), Keys::generate());
        buzz_db::relay_members::add_relay_member(
            state.db.pool(),
            community,
            &owner.public_key().to_hex(),
            "member",
            None,
            &Keys::generate(),
        )
        .await
        .map(|write| write.outcome)
        .expect("owner joins the relay");
        for keys in [&owner, &agent] {
            state
                .db
                .ensure_user(Scope::Home(community), keys.public_key().as_bytes())
                .await
                .expect("ensure user");
        }
        assert!(
            state
                .db
                .set_agent_owner(
                    Scope::Home(community),
                    agent.public_key().as_bytes(),
                    owner.public_key().as_bytes(),
                )
                .await
                .expect("link the agent to its owner"),
            "the agent is linked to its owner"
        );
        Self {
            state,
            tenant,
            host,
            owner,
            agent,
        }
    }

    /// A live, authenticated connection for `reader` that local fan-out can
    /// reach, and the receiver of its frames.
    fn live_conn(
        &self,
        reader: &Keys,
    ) -> (
        Arc<crate::connection::ConnectionState>,
        tokio::sync::mpsc::Receiver<Message>,
    ) {
        let (conn, rx) = test_conn(&self.tenant, reader);
        self.state.conn_manager.register(
            conn.conn_id,
            conn.send_tx.clone(),
            tokio::sync::mpsc::channel(4).0,
            tokio::sync::mpsc::channel(1).0,
            None,
            conn.cancel.clone(),
            self.tenant.community(),
            Arc::new(std::sync::atomic::AtomicU8::new(0)),
            Arc::new(tokio::sync::Mutex::new(Default::default())),
            3,
            crate::state::CommunityConnectionControl::new(conn.cancel.clone()),
        );
        self.state
            .conn_manager
            .set_authenticated_pubkey(conn.conn_id, reader.public_key().to_bytes().to_vec());
        (conn, rx)
    }

    /// Sends one REQ on `conn` and returns its answer: `Ok(())` at EOSE,
    /// `Err(reason)` when the relay closes it.
    async fn req(
        &self,
        conn: &Arc<crate::connection::ConnectionState>,
        rx: &mut tokio::sync::mpsc::Receiver<Message>,
        filter: Value,
    ) -> Result<(), String> {
        let filter: nostr::Filter = serde_json::from_value(filter).expect("filter");
        crate::handlers::req::handle_req(
            "observer".into(),
            vec![filter],
            vec![None],
            conn.clone(),
            self.state.clone(),
        )
        .await;
        loop {
            let message = next_frame(rx).await.expect("REQ answered");
            match message[0].as_str() {
                Some("EOSE") => return Ok(()),
                Some("CLOSED") => return Err(message[2].as_str().unwrap_or("").to_owned()),
                Some("EVENT") => continue,
                other => panic!("unexpected frame {other:?}: {message}"),
            }
        }
    }

    /// A kind 24200 frame from `from` to `to`; `agent` names the agent.
    fn frame(&self, from: &Keys, to: &Keys, frame: &str, created_at: Timestamp) -> Event {
        self.frame_with(
            from,
            to,
            frame,
            created_at,
            &json!({"type": "test"}),
            Vec::new(),
        )
    }

    /// [`Self::frame`] with an explicit payload and `extra` tags after the
    /// routing tags.
    fn frame_with(
        &self,
        from: &Keys,
        to: &Keys,
        frame: &str,
        created_at: Timestamp,
        payload: &Value,
        extra: Vec<Tag>,
    ) -> Event {
        let content = encrypt_observer_payload(from, &to.public_key(), payload).expect("encrypt");
        let mut tags = vec![
            Tag::parse(["p", &to.public_key().to_hex()]).expect("p"),
            Tag::parse([OBSERVER_AGENT_TAG, &self.agent.public_key().to_hex()]).expect("agent"),
            Tag::parse([OBSERVER_FRAME_TAG, frame]).expect("frame"),
        ];
        tags.extend(extra);
        EventBuilder::new(Kind::Custom(KIND_AGENT_OBSERVER_FRAME as u16), content)
            .tags(tags)
            .custom_created_at(created_at)
            .sign_with_keys(from)
            .expect("sign frame")
    }

    /// Uses up `limiter`'s budget for this fixture's agent, as 100 frames
    /// would. The window starts 30 s from now (`Instant::duration_since`
    /// saturates to zero), so a runner that stalls for a second during the
    /// HTTP round trip still finds the budget spent.
    fn exhaust(&self, control: bool) {
        let limiter = if control {
            &self.state.observer_control_rate_limiter
        } else {
            &self.state.observer_rate_limiter
        };
        limiter.insert(
            (self.tenant.community(), self.agent.public_key().to_bytes()),
            (
                100,
                std::time::Instant::now() + std::time::Duration::from_secs(30),
            ),
        );
    }

    /// `POST /events` with a payload-bound NIP-98 proof signed by `caller`,
    /// plus the owner's NIP-OA credential when `caller` is the agent.
    async fn post(&self, caller: &Keys, event: &Event) -> (axum::http::StatusCode, Value) {
        let body = serde_json::to_vec(event).expect("event json");
        let proof = EventBuilder::new(Kind::Custom(27235), "")
            .tags([
                Tag::parse(["u", &format!("https://{}/events", self.host)]).expect("u"),
                Tag::parse(["method", "POST"]).expect("method"),
                Tag::parse(["payload", &hex::encode(Sha256::digest(&body))]).expect("payload"),
            ])
            .sign_with_keys(caller)
            .expect("sign proof");
        let mut request = axum::http::Request::builder()
            .method("POST")
            .uri("/events")
            .header("host", &self.host)
            .header("content-type", "application/json")
            .header(
                "authorization",
                format!(
                    "Nostr {}",
                    base64::engine::general_purpose::STANDARD
                        .encode(serde_json::to_vec(&proof).expect("proof json"))
                ),
            );
        if caller.public_key() == self.agent.public_key() {
            let credential =
                buzz_sdk::nip_oa::compute_auth_tag(&self.owner, &self.agent.public_key(), "")
                    .expect("NIP-OA credential");
            request = request.header("x-auth-tag", credential);
        }
        let response = crate::router::build_router(self.state.clone())
            .oneshot(request.body(axum::body::Body::from(body)).expect("request"))
            .await
            .expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn stored_frames(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM events WHERE community_id = $1 AND kind = $2")
            .bind(self.tenant.community().as_uuid())
            .bind(KIND_AGENT_OBSERVER_FRAME as i32)
            .fetch_one(self.state.db.pool())
            .await
            .expect("count frames")
    }
}

/// The next relay frame on `rx`, or `None` after a short wait.
async fn next_frame(rx: &mut tokio::sync::mpsc::Receiver<Message>) -> Option<Value> {
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .ok()??;
        if let Message::Text(text) = frame {
            return Some(serde_json::from_str(&text).expect("relay frame"));
        }
    }
}

/// The IDs of the events delivered on `rx` until it goes quiet.
async fn delivered(rx: &mut tokio::sync::mpsc::Receiver<Message>) -> Vec<String> {
    let mut ids = Vec::new();
    while let Some(message) = next_frame(rx).await {
        if message[0] == "EVENT" {
            ids.push(message[2]["id"].as_str().expect("id").to_owned());
        }
    }
    ids
}

/// An owner's REQ may name the agents it owns, and then receives the control
/// frames another of its devices sends them over HTTP. A stranger, or an owner
/// whose filter also names an agent it doesn't own, is refused.
/// Mutation: drop the `owned_agents_cached` call in `handle_admitted_req` →
/// RED (the owner's REQ is closed); drop the 24200 dispatch in
/// `submit_event_authed` → RED (the frame never reaches the subscriber).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn owner_subscribes_to_owned_agents_control_frames() {
    let f = Fixture::new().await;
    let agent_hex = f.agent.public_key().to_hex();
    let control = |p: Vec<String>| json!({"kinds": [KIND_AGENT_OBSERVER_FRAME], "#p": p});

    let stranger = Keys::generate();
    let (conn, mut rx) = f.live_conn(&stranger);
    let refused = f
        .req(&conn, &mut rx, control(vec![agent_hex.clone()]))
        .await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|r| r.starts_with("restricted:")),
        "a stranger naming the agent: {refused:?}"
    );

    let (conn, mut rx) = f.live_conn(&f.owner);
    let unowned = Keys::generate().public_key().to_hex();
    let mixed = f
        .req(&conn, &mut rx, control(vec![agent_hex.clone(), unowned]))
        .await;
    assert!(
        mixed.as_ref().is_err_and(|r| r.starts_with("restricted:")),
        "an owned and an unowned agent in one filter: {mixed:?}"
    );

    f.req(&conn, &mut rx, control(vec![agent_hex]))
        .await
        .expect("the owner may name its agent");
    let stop = f.frame(&f.owner, &f.agent, OBSERVER_FRAME_CONTROL, Timestamp::now());
    let (status, body) = f.post(&f.owner, &stop).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["accepted"], true, "{body}");
    assert_eq!(delivered(&mut rx).await, vec![stop.id.to_hex()]);
    assert_eq!(
        f.stored_frames().await,
        0,
        "observer frames are never stored"
    );
}

/// An agent admitted only through its owner's NIP-OA credential posts
/// telemetry over NIP-98; it reaches the owner's subscription and is not
/// stored. A frame whose author is not the NIP-98 caller, a frame to someone
/// who doesn't own the agent, and a stale frame are refused and not delivered.
/// Mutation: drop the author check in `publish_http_agent_observer` → RED;
/// route 24200 to `ingest_event` instead → RED.
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn agent_telemetry_over_nip98_reaches_its_owner() {
    let f = Fixture::new().await;
    let (conn, mut rx) = f.live_conn(&f.owner);
    f.req(
        &conn,
        &mut rx,
        json!({"kinds": [KIND_AGENT_OBSERVER_FRAME], "#p": [f.owner.public_key().to_hex()]}),
    )
    .await
    .expect("the owner subscribes to its own telemetry");

    let telemetry = f.frame(
        &f.agent,
        &f.owner,
        OBSERVER_FRAME_TELEMETRY,
        Timestamp::now(),
    );
    let (status, body) = f.post(&f.agent, &telemetry).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(body["accepted"], true, "{body}");
    assert_eq!(delivered(&mut rx).await, vec![telemetry.id.to_hex()]);

    let another = f.frame(
        &f.agent,
        &f.owner,
        OBSERVER_FRAME_TELEMETRY,
        Timestamp::now(),
    );
    let (status, body) = f.post(&f.owner, &another).await;
    assert!(
        status.is_client_error(),
        "posted by someone else: {status} {body}"
    );

    let stranger = Keys::generate();
    let misrouted = f.frame(
        &f.agent,
        &stranger,
        OBSERVER_FRAME_TELEMETRY,
        Timestamp::now(),
    );
    let (status, body) = f.post(&f.agent, &misrouted).await;
    assert!(status.is_client_error(), "to a non-owner: {status} {body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("restricted:")),
        "{body}"
    );

    let stale_at = Timestamp::from_secs(Timestamp::now().as_secs() - 600);
    let stale = f.frame(&f.agent, &f.owner, OBSERVER_FRAME_TELEMETRY, stale_at);
    let (status, body) = f.post(&f.agent, &stale).await;
    assert!(status.is_client_error(), "stale: {status} {body}");

    assert!(
        delivered(&mut rx).await.is_empty(),
        "refused frames are not delivered"
    );
    assert_eq!(
        f.stored_frames().await,
        0,
        "observer frames are never stored"
    );
}

/// Over HTTP, where the 1 MiB body limit is the only other bound, a frame
/// with more tags or bytes than a real frame needs is refused with 400 and
/// not delivered, while a frame carrying the largest plaintext buzz-acp
/// packs (a full batch envelope) still goes through.
/// Mutation: drop `check_observer_frame_size` from
/// `publish_agent_observer_frame` → RED (the padded frame is accepted).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn oversized_frame_over_http_is_refused() {
    let f = Fixture::new().await;
    let (conn, mut rx) = f.live_conn(&f.owner);
    f.req(
        &conn,
        &mut rx,
        json!({"kinds": [KIND_AGENT_OBSERVER_FRAME], "#p": [f.owner.public_key().to_hex()]}),
    )
    .await
    .expect("the owner subscribes to its own telemetry");

    for (tags, refusal) in [
        (40, "invalid: observer frame has too many tags"),
        (8, "invalid: observer frame too large"),
    ] {
        let padding = (0..tags)
            .map(|i| Tag::parse(["x", &format!("{i}-{}", "y".repeat(16 * 1024))]).expect("x"))
            .collect();
        let padded = f.frame_with(
            &f.agent,
            &f.owner,
            OBSERVER_FRAME_TELEMETRY,
            Timestamp::now(),
            &json!({"type": "test"}),
            padding,
        );
        let (status, body) = f.post(&f.agent, &padded).await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|e| e.starts_with(refusal)),
            "{tags} padding tags: {body}"
        );
    }

    // `{"pad":"…","type":"test"}` at 65,408 bytes, the largest plaintext the
    // nostr crate's NIP-44 encrypts; it pads to the largest ciphertext.
    let pad = "z".repeat(65_536 - 128 - 24);
    let largest = f.frame_with(
        &f.agent,
        &f.owner,
        OBSERVER_FRAME_TELEMETRY,
        Timestamp::now(),
        &json!({"type": "test", "pad": pad}),
        vec![Tag::parse(["h", &Uuid::new_v4().to_string()]).expect("h")],
    );
    assert_eq!(
        largest.content.len(),
        buzz_core::observer::NIP44_MAX_CONTENT_LEN,
        "the frame carries the largest NIP-44 content"
    );
    let (status, body) = f.post(&f.agent, &largest).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    assert_eq!(delivered(&mut rx).await, vec![largest.id.to_hex()]);
}

/// A rate-limited frame over HTTP is 429, not 400. Telemetry and control
/// count separately: the agent's spent telemetry budget leaves its owner's
/// control frames through, until the control budget is spent too.
/// Mutation: map `rate-limited` back to 400 in `rejected_status` → RED;
/// share one bucket for both directions → RED (the control frame is 429).
#[tokio::test]
#[ignore = "requires Postgres and Redis"]
async fn rate_limited_frames_over_http_are_429() {
    let f = Fixture::new().await;
    f.exhaust(false);
    let telemetry = f.frame(
        &f.agent,
        &f.owner,
        OBSERVER_FRAME_TELEMETRY,
        Timestamp::now(),
    );
    let (status, body) = f.post(&f.agent, &telemetry).await;
    assert_eq!(status, axum::http::StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("rate-limited:")),
        "{body}"
    );

    let stop = f.frame(&f.owner, &f.agent, OBSERVER_FRAME_CONTROL, Timestamp::now());
    let (status, body) = f.post(&f.owner, &stop).await;
    assert_eq!(
        status,
        axum::http::StatusCode::OK,
        "telemetry must not starve control: {body}"
    );

    f.exhaust(true);
    let again = f.frame(&f.owner, &f.agent, OBSERVER_FRAME_CONTROL, Timestamp::now());
    let (status, body) = f.post(&f.owner, &again).await;
    assert_eq!(status, axum::http::StatusCode::TOO_MANY_REQUESTS, "{body}");
}
