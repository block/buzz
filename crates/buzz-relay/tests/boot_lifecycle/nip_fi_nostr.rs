//! NIP-FI client and agent admission through the relay's real HTTP and WS listeners.

use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{SinkExt, StreamExt};
use nostr::{Event, EventBuilder, Keys, Kind, Tag, Timestamp};
use reqwest::StatusCode;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, protocol::frame::coding::CloseCode, Error, Message},
    MaybeTlsStream, WebSocketStream,
};

use super::{
    postgres_tests::{reserve_closed_port, wait_for_readiness},
    RelayProcess, VALID_RELAY_PRIVATE_KEY,
};

const A: &str = "alpha.example.org";
const B: &str = "beta.example.org";
const CLOSED: &str = "closed.example.org";
const DISABLED: &str = "disabled.example.org";
const TIMEOUT: Duration = Duration::from_secs(5);
const EVIDENCE_HEADER: &str = "nostr-federated-identity";
const ASSERTION_KIND: u16 = 27236;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refusal {
    Evidence,
    Admission,
}

impl Refusal {
    fn http_body(self) -> &'static str {
        match self {
            Self::Evidence => "evidence rejected\n",
            Self::Admission => "authorization denied\n",
        }
    }
}

const DENIED_NOTICE: &str = "restricted: authorization denied";

struct Relay {
    _process: RelayProcess,
    addr: String,
    http: reqwest::Client,
}

impl Relay {
    fn start(policy: Option<Value>) -> Self {
        let database_url = std::env::var("DATABASE_URL").expect("isolated test database");
        let redis_url = std::env::var("REDIS_URL").expect("test Redis URL");
        let health_port = reserve_closed_port();
        let health = health_port.to_string();
        let metrics = reserve_closed_port().to_string();
        let addr = format!("127.0.0.1:{}", reserve_closed_port());
        let policy = policy.map(|value| value.to_string());
        let mut env = vec![
            ("BUZZ_RELAY_PRIVATE_KEY", VALID_RELAY_PRIVATE_KEY),
            ("BUZZ_BIND_ADDR", &addr),
            ("BUZZ_HEALTH_PORT", &health),
            ("BUZZ_METRICS_PORT", &metrics),
            ("DATABASE_URL", &database_url),
            ("REDIS_URL", &redis_url),
            ("RELAY_URL", "ws://relay.example.org"),
            ("BUZZ_MULTI_COMMUNITY_RELAY", "true"),
            ("BUZZ_GIT_CONFORMANCE_PROBE", "false"),
        ];
        if let Some(policy) = &policy {
            env.push(("BUZZ_NIP_FI_NOSTR_POLICY", policy));
        }
        let mut process = RelayProcess::spawn(&env);
        let readiness = wait_for_readiness(&mut process, health_port);
        if !readiness.starts_with("HTTP/1.1 200") {
            let output = match process.try_wait() {
                Some(status) => process.collect(status),
                None => process.terminate(),
            };
            panic!(
                "relay startup failed: {readiness}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        Self {
            _process: process,
            addr,
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(TIMEOUT)
                .build()
                .unwrap(),
        }
    }

    async fn http_post(
        &self,
        host: &str,
        keys: &Keys,
        evidence: &[String],
        path: &str,
        body: String,
    ) -> (StatusCode, String) {
        let proof = EventBuilder::new(Kind::HttpAuth, "")
            .tags([
                tag(["u", &format!("http://{host}{path}")]),
                tag(["method", "POST"]),
                tag(["payload", &hex::encode(Sha256::digest(&body))]),
                tag(["nonce", &uuid::Uuid::new_v4().to_string()]),
            ])
            .sign_with_keys(keys)
            .unwrap();
        let proof = STANDARD.encode(serde_json::to_vec(&proof).unwrap());
        let mut request = self
            .http
            .post(format!("http://{}{path}", self.addr))
            .header("host", host)
            .header("authorization", format!("Nostr {proof}"))
            .header("content-type", "application/json");
        for value in evidence {
            request = request.header(EVIDENCE_HEADER, value);
        }
        let response = request.body(body).send().await.expect("HTTP response");
        (response.status(), response.text().await.unwrap())
    }

    async fn ws_auth(
        &self,
        host: &str,
        keys: &Keys,
        evidence: &[String],
    ) -> Result<(Socket, Value), StatusCode> {
        let mut request = format!("ws://{}/", self.addr)
            .into_client_request()
            .unwrap();
        request.headers_mut().insert("host", host.parse().unwrap());
        for value in evidence {
            request
                .headers_mut()
                .append(EVIDENCE_HEADER, value.parse().unwrap());
        }
        let (mut socket, _) = match tokio::time::timeout(TIMEOUT, connect_async(request))
            .await
            .expect("WebSocket upgrade deadline")
        {
            Ok(upgrade) => upgrade,
            Err(Error::Http(response)) => return Err(response.status()),
            Err(error) => panic!("WebSocket upgrade failed: {error}"),
        };
        let challenge = ws_frame(&mut socket, |frame| frame[0] == "AUTH").await;
        let auth = EventBuilder::auth(
            challenge[1].as_str().expect("NIP-42 challenge"),
            format!("ws://{host}").parse().unwrap(),
        )
        .sign_with_keys(keys)
        .unwrap();
        let id = auth.id.to_hex();
        send(&mut socket, json!(["AUTH", auth])).await;
        let outcome = ws_frame(&mut socket, |frame| {
            (frame[0] == "OK" && frame[1] == id)
                || (frame[0] == "NOTICE" && frame[1] == DENIED_NOTICE)
        })
        .await;
        Ok((socket, outcome))
    }

    async fn query(&self, host: &str, keys: &Keys, evidence: &[String]) -> (StatusCode, String) {
        self.http_post(
            host,
            keys,
            evidence,
            "/query",
            json!([{"kinds": [0], "limit": 1}]).to_string(),
        )
        .await
    }

    async fn assert_admitted(&self, host: &str, keys: &Keys, evidence: &[String]) -> Socket {
        let (status, body) = self.query(host, keys, evidence).await;
        assert_eq!(status, StatusCode::OK, "HTTP {host}: {body}");
        assert!(serde_json::from_str::<Value>(&body).unwrap().is_array());

        let (socket, reply) = self
            .ws_auth(host, keys, evidence)
            .await
            .unwrap_or_else(|denial| panic!("WS {host} denied at upgrade: {denial:?}"));
        assert_eq!(reply[2], true, "WS {host}: {reply}");
        socket
    }

    async fn assert_denied(
        &self,
        label: &str,
        host: &str,
        keys: &Keys,
        evidence: &[String],
        class: Refusal,
    ) {
        let (status, body) = self.query(host, keys, evidence).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::FORBIDDEN, class.http_body()),
            "HTTP {label} at {host}",
        );
        match self.ws_auth(host, keys, evidence).await {
            Err(status) if class == Refusal::Evidence => assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "WS upgrade {label} at {host}",
            ),
            Ok((mut socket, reply)) if class == Refusal::Admission => {
                assert_eq!(reply, json!(["NOTICE", DENIED_NOTICE]), "WS {label}");
                let close = tokio::time::timeout(TIMEOUT, async {
                    loop {
                        match socket.next().await {
                            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                            frame => break frame,
                        }
                    }
                })
                .await
                .expect("WS denial close deadline");
                assert!(
                    matches!(close, Some(Ok(Message::Close(Some(frame)))) if frame.code == CloseCode::Policy),
                    "WS {label} must end the refused session",
                );
            }
            Err(denial) => panic!("WS {label} denied at the wrong phase: {denial:?}"),
            Ok((_, reply)) => panic!("WS {label} unexpectedly upgraded: {reply}"),
        }
    }
}

fn tag<const N: usize>(parts: [&str; N]) -> Tag {
    Tag::parse(parts).unwrap()
}

async fn send(socket: &mut Socket, frame: Value) {
    tokio::time::timeout(TIMEOUT, socket.send(Message::text(frame.to_string())))
        .await
        .expect("WebSocket send deadline")
        .expect("WebSocket send");
}

async fn ws_frame(socket: &mut Socket, matches: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if matches(&frame) {
                        return frame;
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => panic!("expected a matching frame on the socket, got {other:?}"),
            }
        }
    })
    .await
    .expect("deadline waiting for matching WebSocket frame")
}

// Use the documented wire format directly. A production encoder and decoder could
// otherwise agree with each other while breaking clients that follow the NIP.
fn assertion(keys: &Keys, host: &str, issued: u64, expires: u64, auth: Option<Tag>) -> Event {
    EventBuilder::new(Kind::Custom(ASSERTION_KIND), "")
        .custom_created_at(Timestamp::from_secs(issued))
        .tags([
            tag(["aud", &format!("https://{host}")]),
            tag(["expiration", &expires.to_string()]),
        ])
        .tags(auth)
        .sign_with_keys(keys)
        .unwrap()
}

fn carrier(event: &Event) -> String {
    format!(
        "Nostr {}",
        STANDARD.encode(serde_json::to_vec(event).unwrap())
    )
}

fn delegation(owner: &Keys, agent: &Keys, conditions: &str) -> Tag {
    let auth = buzz_sdk::nip_oa::compute_auth_tag(owner, &agent.public_key(), conditions).unwrap();
    buzz_sdk::nip_oa::parse_auth_tag(&auth).unwrap()
}

async fn seed(host: &str, members_only: bool) {
    use sqlx::Connection as _;

    let database_url = std::env::var("DATABASE_URL").expect("isolated test database");
    let mut db = sqlx::PgConnection::connect(&database_url).await.unwrap();
    sqlx::query("INSERT INTO communities (id, host, require_relay_membership) VALUES ($1, $2, $3)")
        .bind(uuid::Uuid::new_v4())
        .bind(host)
        .bind(members_only)
        .execute(&mut db)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn default_off_preserves_ordinary_nostr_admission() {
    let relay = Relay::start(None);
    seed(A, false).await;
    let client = Keys::generate();
    relay.assert_admitted(A, &client, &[]).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn default_off_rejects_a_valid_virtual_carrier() {
    let relay = Relay::start(None);
    seed(A, false).await;
    let client = Keys::generate();
    let now = Timestamp::now().as_secs();
    let evidence = carrier(&assertion(&client, A, now, now + 120, None));
    relay
        .assert_denied(
            "valid assertion with policy unset",
            A,
            &client,
            &[evidence],
            Refusal::Evidence,
        )
        .await;
}

// FI-TRACE-VIRTUAL-SELF, FI-TRACE-VIRTUAL-COMMUNITY, FI-TRACE-VIRTUAL-MEMBERSHIP
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn virtual_client_trust_is_host_bound_and_does_not_add_membership() {
    let client = Keys::generate();
    let client_hex = client.public_key().to_hex();
    let relay = Relay::start(Some(json!({
        "version": 1,
        "communities": {
            format!("https://{A}"): [&client_hex],
            format!("https://{B}"): [&client_hex],
            format!("https://{CLOSED}"): [&client_hex],
        },
    })));
    // The hosts come into existence after startup, exercising runtime resolution.
    for (host, closed) in [(A, false), (B, false), (CLOSED, true), (DISABLED, false)] {
        seed(host, closed).await;
    }

    let now = Timestamp::now().as_secs();
    let for_host = |host| carrier(&assertion(&client, host, now, now + 120, None));
    let alpha = [for_host(A)];
    relay.assert_admitted(A, &client, &alpha).await;
    relay.assert_admitted(B, &client, &[for_host(B)]).await;
    relay
        .assert_denied("wrong audience", B, &client, &alpha, Refusal::Evidence)
        .await;
    relay
        .assert_denied(
            "unconfigured community",
            DISABLED,
            &client,
            &[for_host(DISABLED)],
            Refusal::Evidence,
        )
        .await;
    relay
        .assert_denied(
            "allowlisted client without relay membership",
            CLOSED,
            &client,
            &[for_host(CLOSED)],
            Refusal::Admission,
        )
        .await;

    let other = Keys::generate();
    relay
        .assert_denied(
            "wrong transport proof key",
            A,
            &other,
            &alpha,
            Refusal::Admission,
        )
        .await;
}

// FI-TRACE-VIRTUAL-DELEGATION
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn virtual_delegation_preserves_agent_authorship_and_requires_owner_trust() {
    let owner = Keys::generate();
    let untrusted_owner = Keys::generate();
    let agent = Keys::generate();
    let listed_agent = Keys::generate();
    let listed_agent_hex = listed_agent.public_key().to_hex();
    let relay = Relay::start(Some(json!({
        "version": 1,
        "communities": {
            format!("https://{A}"): [owner.public_key().to_hex(), &listed_agent_hex],
            format!("https://{B}"): [untrusted_owner.public_key().to_hex(), &listed_agent_hex],
        },
    })));
    seed(A, false).await;
    seed(B, false).await;

    let now = Timestamp::now().as_secs();
    let conditions = format!("kind={ASSERTION_KIND}&created_at<{}", now + 120);
    let delegated = |issuer: &Keys, host: &str, issued: u64, conditions: &str| {
        carrier(&assertion(
            &agent,
            host,
            issued,
            now + 120,
            Some(delegation(issuer, &agent, conditions)),
        ))
    };
    let owner_self = carrier(&assertion(&owner, A, now, now + 120, None));
    relay.assert_admitted(A, &owner, &[owner_self]).await;

    let listed_self = [carrier(&assertion(&listed_agent, A, now, now + 120, None))];
    relay.assert_admitted(A, &listed_agent, &listed_self).await;
    let listed_delegation = |scope| {
        carrier(&assertion(
            &listed_agent,
            A,
            now,
            now + 120,
            Some(delegation(&owner, &listed_agent, scope)),
        ))
    };
    relay
        .assert_denied(
            "invalid auth on an otherwise eligible self signer",
            A,
            &listed_agent,
            &[listed_delegation("")],
            Refusal::Evidence,
        )
        .await;
    relay
        .assert_admitted(A, &listed_agent, &[listed_delegation(&conditions)])
        .await;
    relay
        .assert_denied(
            "listed agent with a recorded owner claiming self identity",
            A,
            &listed_agent,
            &listed_self,
            Refusal::Admission,
        )
        .await;
    let neighbor_self = [carrier(&assertion(&listed_agent, B, now, now + 120, None))];
    relay
        .assert_admitted(B, &listed_agent, &neighbor_self)
        .await;

    let evidence = [delegated(&owner, A, now, &conditions)];
    let mut socket = relay.assert_admitted(A, &agent, &evidence).await;

    let profile = EventBuilder::new(Kind::Metadata, r#"{"name":"Example agent"}"#)
        .sign_with_keys(&agent)
        .unwrap();
    let (status, body) = relay
        .http_post(
            A,
            &agent,
            &evidence,
            "/events",
            serde_json::to_string(&profile).unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "agent publish: {body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["accepted"],
        true,
        "{body}"
    );

    let id = profile.id.to_hex();
    send(
        &mut socket,
        json!(["REQ", "agent-profile", {"kinds": [0], "ids": [&id]}]),
    )
    .await;
    let frame = ws_frame(&mut socket, |frame| {
        frame[1] == "agent-profile"
            && matches!(frame[0].as_str(), Some("EVENT" | "EOSE" | "CLOSED"))
    })
    .await;
    assert_eq!(frame[0], "EVENT", "{frame}");
    assert_eq!(frame[2]["id"], id, "{frame}");
    assert_eq!(frame[2]["pubkey"], agent.public_key().to_hex(), "{frame}");

    let stale_delegation = format!("kind={ASSERTION_KIND}&created_at<{}", now - 1);
    for (label, host, rejected) in [
        (
            "agent assertion without delegation",
            A,
            carrier(&assertion(&agent, A, now, now + 120, None)),
        ),
        (
            "delegation by an owner listed only in another community",
            B,
            delegated(&owner, B, now, &conditions),
        ),
        ("unscoped delegation", A, delegated(&owner, A, now, "")),
        (
            "delegation expired at wall-clock time",
            A,
            delegated(&owner, A, now - 60, &stale_delegation),
        ),
    ] {
        relay
            .assert_denied(label, host, &agent, &[rejected], Refusal::Evidence)
            .await;
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn invalid_virtual_evidence_does_not_fall_back_to_ordinary_nostr_auth() {
    let client = Keys::generate();
    let relay = Relay::start(Some(json!({
        "version": 1,
        "communities": {format!("https://{A}"): [client.public_key().to_hex()]},
    })));
    seed(A, false).await;

    let now = Timestamp::now().as_secs();
    let event = assertion(&client, A, now, now + 120, None);
    let valid = carrier(&event);
    relay
        .assert_admitted(A, &client, std::slice::from_ref(&valid))
        .await;

    let mut damaged = serde_json::to_value(event).unwrap();
    damaged["sig"] = json!("00".repeat(64));
    let damaged = format!(
        "Nostr {}",
        STANDARD.encode(serde_json::to_vec(&damaged).unwrap())
    );
    let expired = carrier(&assertion(&client, A, now - 60, now - 1, None));
    for (label, evidence) in [
        ("malformed encoding", vec!["Nostr %%%".to_owned()]),
        ("invalid signature", vec![damaged]),
        ("expired assertion", vec![expired]),
        (
            "duplicate evidence fields",
            vec![valid.clone(), valid.clone()],
        ),
        (
            "mixed evidence schemes",
            vec![format!("{valid}, Bearer other")],
        ),
    ] {
        relay
            .assert_denied(label, A, &client, &evidence, Refusal::Evidence)
            .await;
    }
}
