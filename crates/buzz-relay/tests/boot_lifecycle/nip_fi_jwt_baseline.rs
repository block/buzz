//! Local external-JWT NIP-FI end-to-end baseline against a real `buzz-relay`
//! process, PostgreSQL, Redis, and an in-process loopback mesh JWKS server.
//!
//! Uses only ephemeral local test keys (`ring` P-256 EC keypair + fresh Nostr
//! keypairs): no external IdP, no network egress, and no hardcoded private key
//! fixtures.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine as _,
};
use futures_util::{SinkExt, StreamExt};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use reqwest::{Method, StatusCode};
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, protocol::frame::coding::CloseCode, Error, Message},
    MaybeTlsStream, WebSocketStream,
};

use super::{RelayProcess, VALID_RELAY_PRIVATE_KEY};

const ALPHA: &str = "jwt-alpha.example.org";
const BETA: &str = "jwt-beta.example.org";
const MIXED: &str = "jwt-mixed.example.org";
const OPERATOR: &str = "operator.example.org";
const OPERATOR_PATH: &str = "/operator/communities/nip-fi-allowlist";
const COMMUNITY_PATH: &str = "/api/nip-fi/allowlist";
const ADD_KIND: u16 = 9037;
const REMOVE_KIND: u16 = 9038;
const CMD_AUD: &str = "https://jwt-cmd.example.org";
const ISSUER: &str = "https://idp.example.org";
const CMD_PRINCIPAL: &str = "disconnect-admin@idp.example.org";
const KID: &str = "local-es256-1";
const TIMEOUT: Duration = Duration::from_secs(5);
const EVIDENCE_HEADER: &str = "nostr-federated-identity";
const DENIED_NOTICE: &str = "restricted: authorization denied";

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn reserve_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("ephemeral local_addr")
        .port()
}

fn wait_for_ready(process: &mut RelayProcess, health_port: u16) -> String {
    use std::io::{Read, Write};
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut last = String::from("no response");
    while std::time::Instant::now() < deadline {
        if let Some(status) = process.try_wait() {
            return format!("process exited early: {status}");
        }
        if let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", health_port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let _ = stream.write_all(
                b"GET /_readiness HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            );
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf);
            let text = String::from_utf8_lossy(&buf).into_owned();
            if text.starts_with("HTTP/1.1 200") {
                return text;
            }
            if !text.is_empty() {
                last = text;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    last
}

struct LocalJwksIssuer {
    encoding_key: EncodingKey,
    jwks_uri: String,
    fetches: Arc<AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    addr: std::net::SocketAddr,
    server: Option<std::thread::JoinHandle<()>>,
}

impl Drop for LocalJwksIssuer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
        if let Some(handle) = self.server.take() {
            let _ = handle.join();
        }
    }
}

impl LocalJwksIssuer {
    async fn start() -> Self {
        let rng = ring::rand::SystemRandom::new();
        let algorithm = &ECDSA_P256_SHA256_FIXED_SIGNING;
        let der = EcdsaKeyPair::generate_pkcs8(algorithm, &rng).expect("generate P-256 key");
        let pair =
            EcdsaKeyPair::from_pkcs8(algorithm, der.as_ref(), &rng).expect("parse P-256 key");
        let public = pair.public_key().as_ref();
        assert_eq!(public.len(), 65);
        assert_eq!(public[0], 4);

        let jwks_body = serde_json::to_string(&json!({
            "keys": [{
                "kty": "EC",
                "crv": "P-256",
                "use": "sig",
                "alg": "ES256",
                "kid": KID,
                "x": URL_SAFE_NO_PAD.encode(&public[1..33]),
                "y": URL_SAFE_NO_PAD.encode(&public[33..65]),
            }]
        }))
        .expect("serialize JWKS");

        // Mesh JWKS transport requires a DNS hostname (not an IP literal) and
        // pins the first loopback address returned by resolving `localhost`.
        let bind_addr = std::net::ToSocketAddrs::to_socket_addrs(&("localhost", 0))
            .expect("resolve localhost")
            .find(|a| a.ip().is_loopback())
            .expect("localhost must resolve to a loopback address");
        let listener = std::net::TcpListener::bind(bind_addr).expect("bind local JWKS listener");
        let addr = listener.local_addr().expect("JWKS local addr");
        let jwks_uri = format!("http://localhost:{}/.well-known/jwks.json", addr.port());
        let fetches = Arc::new(AtomicUsize::new(0));
        let fetches_clone = Arc::clone(&fetches);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            while !stop_clone.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_clone.load(Ordering::SeqCst) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or_default();
                if first.starts_with("GET /.well-known/jwks.json ") {
                    fetches_clone.fetch_add(1, Ordering::SeqCst);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        jwks_body.len(),
                        jwks_body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });

        Self {
            encoding_key: EncodingKey::from_ec_der(der.as_ref()),
            jwks_uri,
            fetches,
            stop,
            addr,
            server: Some(server),
        }
    }

    fn issuer_env_json(&self) -> String {
        json!([{
            "issuer": ISSUER,
            "command_audiences": [CMD_AUD],
            "token_class": "nip-fi+jwt",
            "freshness": "offline-jwt",
            "algorithms": ["ES256"],
            "jwks_uri": self.jwks_uri,
            "jwks_transport": "mesh",
            "jwks_refresh_interval_seconds": 300,
            "jwks_hard_deadline_seconds": 3600,
            "skew_seconds": 30,
            "maximum_assertion_age_seconds": 600,
            "maximum_command_age_seconds": 30,
            "authorized_principals": [CMD_PRINCIPAL],
            "deny_set_capacity": 1000,
        }])
        .to_string()
    }

    fn mint_person_jwt(&self, aud: &str, subject: &str, pubkey: &Keys) -> String {
        let now = chrono::Utc::now().timestamp();
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(KID.to_owned());
        header.typ = Some("nip-fi+jwt".to_owned());
        let claims = json!({
            "iss": ISSUER,
            "sub": subject,
            "aud": aud,
            "iat": now,
            "exp": now + 300,
            "nostr_pubkey": pubkey.public_key().to_hex(),
        });
        jsonwebtoken::encode(&header, &claims, &self.encoding_key).expect("encode person JWT")
    }

    fn mint_agent_jwt(&self, aud: &str, subject: &str, agent: &Keys, owner: &Keys) -> String {
        let now = chrono::Utc::now().timestamp();
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(KID.to_owned());
        header.typ = Some("nip-fi-agent+jwt".to_owned());
        let claims = json!({
            "iss": ISSUER,
            "sub": subject,
            "aud": aud,
            "iat": now,
            "exp": now + 300,
            "nostr_pubkey": agent.public_key().to_hex(),
            "nostr_owner_pubkey": owner.public_key().to_hex(),
        });
        jsonwebtoken::encode(&header, &claims, &self.encoding_key).expect("encode agent JWT")
    }

    fn mint_disconnect_jwt(&self, target: &Keys) -> String {
        let now = chrono::Utc::now().timestamp();
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(KID.to_owned());
        header.typ = Some(buzz_auth::COMMAND_JWT_TYP.to_owned());
        let claims = json!({
            "iss": ISSUER,
            "aud": CMD_AUD,
            "sub": CMD_PRINCIPAL,
            "iat": now,
            "exp": now + 30,
            "jti": uuid::Uuid::new_v4().to_string(),
            "method": "POST",
            "path": "/api/nip-fi/disconnect",
            "cmd": "disconnect",
            "target_pubkey": target.public_key().to_hex(),
            "until": now + 300,
        });
        jsonwebtoken::encode(&header, &claims, &self.encoding_key).expect("encode command JWT")
    }

    fn mint_with_unrelated_key(aud: &str, subject: &str, pubkey: &Keys) -> String {
        let rng = ring::rand::SystemRandom::new();
        let der = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .expect("generate unrelated key");
        let key = EncodingKey::from_ec_der(der.as_ref());
        let now = chrono::Utc::now().timestamp();
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(KID.to_owned());
        header.typ = Some("nip-fi+jwt".to_owned());
        let claims = json!({
            "iss": ISSUER,
            "sub": subject,
            "aud": aud,
            "iat": now,
            "exp": now + 300,
            "nostr_pubkey": pubkey.public_key().to_hex(),
        });
        jsonwebtoken::encode(&header, &claims, &key).expect("encode forged JWT")
    }
}

struct LiveRelay {
    _process: RelayProcess,
    addr: String,
    http: reqwest::Client,
    operator: Keys,
}

impl LiveRelay {
    fn start(issuer_env: &str, communities_env: &str) -> Self {
        let database_url = std::env::var("DATABASE_URL").expect("isolated test database");
        let redis_url = std::env::var("REDIS_URL").expect("test Redis URL");
        let health_port = reserve_port();
        let health = health_port.to_string();
        let metrics = reserve_port().to_string();
        let addr = format!("127.0.0.1:{}", reserve_port());
        let operator = Keys::generate();
        let operator_key = operator.public_key().to_hex();
        let operator_origin = format!("http://{OPERATOR}");
        let env: Vec<(&str, &str)> = vec![
            ("BUZZ_RELAY_PRIVATE_KEY", VALID_RELAY_PRIVATE_KEY),
            ("BUZZ_BIND_ADDR", &addr),
            ("BUZZ_HEALTH_PORT", &health),
            ("BUZZ_METRICS_PORT", &metrics),
            ("DATABASE_URL", &database_url),
            ("REDIS_URL", &redis_url),
            ("RELAY_URL", "ws://relay.example.org"),
            ("RELAY_OPERATOR_API_ORIGIN", &operator_origin),
            ("RELAY_OPERATOR_PUBKEYS", &operator_key),
            ("BUZZ_MULTI_COMMUNITY_RELAY", "true"),
            ("BUZZ_GIT_CONFORMANCE_PROBE", "false"),
            ("BUZZ_NIP_FI_MODE", "enforce"),
            ("BUZZ_NIP_FI_COMMUNITY_SOURCE", "env"),
            ("BUZZ_NIP_FI_ISSUERS", issuer_env),
            ("BUZZ_NIP_FI_COMMUNITIES", communities_env),
            ("BUZZ_NIP_FI_MAX_CONNECTION_LIFETIME_SECS", "600"),
        ];
        let mut process = RelayProcess::spawn(&env);
        let readiness = wait_for_ready(&mut process, health_port);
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
            operator,
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(TIMEOUT)
                .build()
                .expect("build HTTP client"),
        }
    }

    async fn http_post(
        &self,
        host: &str,
        keys: &Keys,
        evidence: Option<&str>,
        path: &str,
        body: String,
    ) -> (StatusCode, String) {
        let proof = EventBuilder::new(Kind::HttpAuth, "")
            .tags([
                Tag::parse(["u", &format!("http://{host}{path}")]).unwrap(),
                Tag::parse(["method", "POST"]).unwrap(),
                Tag::parse(["nonce", &uuid::Uuid::new_v4().to_string()]).unwrap(),
                Tag::parse(["payload", &hex::encode(Sha256::digest(&body))]).unwrap(),
            ])
            .sign_with_keys(keys)
            .expect("sign NIP-98");
        let proof_b64 = STANDARD.encode(serde_json::to_vec(&proof).unwrap());
        let mut req = self
            .http
            .request(Method::POST, format!("http://{}{path}", self.addr))
            .header("host", host)
            .header("authorization", format!("Nostr {proof_b64}"))
            .header("content-type", "application/json")
            .body(body);
        if let Some(ev) = evidence {
            req = req.header(EVIDENCE_HEADER, ev);
        }
        let resp = req.send().await.expect("HTTP POST response");
        (resp.status(), resp.text().await.expect("HTTP body"))
    }

    async fn query(&self, host: &str, keys: &Keys, evidence: Option<&str>) -> (StatusCode, String) {
        self.http_post(
            host,
            keys,
            evidence,
            "/query",
            json!([{"kinds": [0], "limit": 1}]).to_string(),
        )
        .await
    }

    async fn set_allowlist_enabled(&self, community: &SeededCommunity, enabled: bool) {
        let (status, body) = self
            .http_post(
                OPERATOR,
                &self.operator,
                None,
                OPERATOR_PATH,
                json!({
                    "community_id": community.id.as_uuid(),
                    "expected_host": community.host,
                    "enabled": enabled,
                })
                .to_string(),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "operator toggle {}: {body}",
            community.host
        );
    }

    async fn edit_allowlist_key(&self, community: &SeededCommunity, kind: u16, target: &Keys) {
        let event = EventBuilder::new(Kind::Custom(kind), "")
            .tags([
                Tag::public_key(target.public_key()),
                Tag::parse(["aud", &format!("https://{}", community.host)]).unwrap(),
            ])
            .sign_with_keys(&community.owner)
            .expect("sign allowlist edit event");
        let (status, body) = self
            .http_post(
                community.host,
                &community.owner,
                None,
                COMMUNITY_PATH,
                serde_json::to_string(&event).expect("serialize allowlist edit"),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "community edit kind {kind} on {}: {body}",
            community.host
        );
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["accepted"],
            true,
            "{body}"
        );
    }

    async fn disconnect(&self, cmd_jwt: &str, target: &Keys) -> (StatusCode, String) {
        let body = json!({ "pubkey": target.public_key().to_hex() }).to_string();
        let resp = self
            .http
            .request(
                Method::POST,
                format!("http://{}/api/nip-fi/disconnect", self.addr),
            )
            .header("host", "jwt-cmd.example.org")
            .header(EVIDENCE_HEADER, format!("Bearer {cmd_jwt}"))
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .expect("disconnect response");
        (resp.status(), resp.text().await.expect("disconnect body"))
    }

    async fn ws_auth(
        &self,
        host: &str,
        keys: &Keys,
        evidence: Option<&str>,
    ) -> Result<(Socket, Value), StatusCode> {
        let mut req = format!("ws://{}/", self.addr)
            .into_client_request()
            .expect("WS request");
        req.headers_mut().insert("host", host.parse().unwrap());
        if let Some(ev) = evidence {
            req.headers_mut()
                .insert(EVIDENCE_HEADER, ev.parse().unwrap());
        }
        let (mut socket, _) = match tokio::time::timeout(TIMEOUT, connect_async(req))
            .await
            .expect("WS connect deadline")
        {
            Ok(upgrade) => upgrade,
            Err(Error::Http(resp)) => return Err(resp.status()),
            Err(err) => panic!("WS connect failed: {err}"),
        };
        let challenge = next_ws_frame(&mut socket, |f| f[0] == "AUTH").await;
        let auth = EventBuilder::auth(
            challenge[1].as_str().expect("NIP-42 challenge"),
            format!("ws://{host}").parse().unwrap(),
        )
        .sign_with_keys(keys)
        .expect("sign NIP-42");
        let id = auth.id.to_hex();
        send_ws(&mut socket, json!(["AUTH", auth])).await;
        let outcome = next_ws_frame(&mut socket, |f| {
            (f[0] == "OK" && f[1] == id) || (f[0] == "NOTICE" && f[1] == DENIED_NOTICE)
        })
        .await;
        Ok((socket, outcome))
    }
}

async fn send_ws(socket: &mut Socket, frame: Value) {
    tokio::time::timeout(TIMEOUT, socket.send(Message::text(frame.to_string())))
        .await
        .expect("WS send deadline")
        .expect("WS send");
}

async fn next_ws_frame(socket: &mut Socket, matches: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    let frame: Value = serde_json::from_str(&text).expect("WS JSON frame");
                    if matches(&frame) {
                        return frame;
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => panic!("expected matching WS frame, got {other:?}"),
            }
        }
    })
    .await
    .expect("WS frame deadline")
}

async fn assert_ws_eose(socket: &mut Socket, sub_id: &str) {
    send_ws(socket, json!(["REQ", sub_id, {"kinds": [0], "limit": 1}])).await;
    let eose = next_ws_frame(socket, |f| f[0] == "EOSE" && f[1] == sub_id).await;
    assert_eq!(eose[0], "EOSE");
}

async fn assert_ws_closed_policy(socket: &mut Socket, label: &str) {
    let frame = tokio::time::timeout(TIMEOUT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Text(_))) => continue,
                other => break other,
            }
        }
    })
    .await
    .expect("WS close deadline");
    assert!(
        matches!(frame, Some(Ok(Message::Close(Some(ref cf)))) if cf.code == CloseCode::Policy),
        "{label}: expected Close(Policy), got {frame:?}"
    );
}

struct SeededCommunity {
    host: &'static str,
    id: buzz_core::CommunityId,
    owner: Keys,
}

async fn seed_community(host: &'static str) -> SeededCommunity {
    let database_url = std::env::var("DATABASE_URL").expect("isolated test database");
    let db = buzz_db::Db::from_pool(sqlx::PgPool::connect(&database_url).await.unwrap());
    let owner = Keys::generate();
    let relay_keys = Keys::parse(VALID_RELAY_PRIVATE_KEY).unwrap();
    let result = db
        .create_community_with_owner_and_nip_fi_policy(
            buzz_db::Scope::Fleet,
            host,
            &owner.public_key().to_hex(),
            &[],
            false,
            false,
            &relay_keys,
        )
        .await
        .expect("seed test community");
    let buzz_db::CreateCommunityWithOwnerResult::Created(community) = result.outcome else {
        panic!("fixture could not provision {host}");
    };
    SeededCommunity {
        host,
        id: community.id,
        owner,
    }
}

async fn assert_ws_fenced_after_virtual_removal(socket: &mut Socket, sub_id: &str, label: &str) {
    // Either the removal close scan already closed the socket with Close(Policy),
    // or a fresh REQ triggers the per-use virtual grant gate before closing.
    let _ = tokio::time::timeout(
        TIMEOUT,
        socket.send(Message::text(
            json!(["REQ", sub_id, {"kinds": [0], "limit": 1}]).to_string(),
        )),
    )
    .await;
    let outcome = tokio::time::timeout(TIMEOUT, async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Text(text))) => {
                    let frame: Value = serde_json::from_str(&text).expect("WS JSON frame");
                    assert!(
                        !(frame[0] == "EOSE" && frame[1] == sub_id),
                        "{label}: fenced virtual session must never serve EOSE after removal: {frame}"
                    );
                }
                other => break other,
            }
        }
    })
    .await
    .expect("WS fenced close deadline");
    assert!(
        matches!(
            outcome,
            Some(Ok(Message::Close(Some(ref cf)))) if cf.code == CloseCode::Policy
        ) || matches!(outcome, None | Some(Err(_))),
        "{label}: expected fenced virtual session to close with Policy, got {outcome:?}"
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn external_jwt_baseline_admits_http_and_ws_and_enforces_isolation_pairing_and_disconnect() {
    let _ = seed_community(ALPHA).await;
    let _ = seed_community(BETA).await;

    let issuer = LocalJwksIssuer::start().await;
    let communities_env = json!([{
        "canonical_uri": format!("https://{ALPHA}"),
        "authorized_issuers": [ISSUER],
    }])
    .to_string();
    let relay = LiveRelay::start(&issuer.issuer_env_json(), &communities_env);

    assert!(
        issuer.fetches.load(Ordering::SeqCst) >= 1,
        "relay must have fetched JWKS from the local loopback mesh server during startup warm"
    );

    let person = Keys::generate();
    let agent = Keys::generate();
    let intruder = Keys::generate();
    let alpha_aud = format!("https://{ALPHA}");
    let beta_aud = format!("https://{BETA}");

    // 1. Missing evidence denies 401 on HTTP and WS upgrade.
    let (status, body) = relay.query(ALPHA, &person, None).await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::UNAUTHORIZED, "authentication required\n")
    );
    assert_eq!(
        relay.ws_auth(ALPHA, &person, None).await.unwrap_err(),
        StatusCode::UNAUTHORIZED
    );

    // 2. Valid external `nip-fi+jwt` (Person) admits over HTTP NIP-98 and WS NIP-42.
    let person_jwt = issuer.mint_person_jwt(&alpha_aud, "local-person-1", &person);
    let person_bearer = format!("Bearer {person_jwt}");
    let (status, body) = relay.query(ALPHA, &person, Some(&person_bearer)).await;
    assert_eq!(status, StatusCode::OK, "Person HTTP query: {body}");
    assert!(serde_json::from_str::<Value>(&body).unwrap().is_array());

    let (mut person_ws, reply) = relay
        .ws_auth(ALPHA, &person, Some(&person_bearer))
        .await
        .expect("Person WS upgrade");
    assert_eq!(reply[2], true, "Person WS NIP-42 AUTH: {reply}");
    assert_ws_eose(&mut person_ws, "person-sub").await;

    // 3. Valid external `nip-fi-agent+jwt` (Agent owned by Person) admits over HTTP and WS.
    let agent_jwt = issuer.mint_agent_jwt(&alpha_aud, "local-agent-1", &agent, &person);
    let agent_bearer = format!("Bearer {agent_jwt}");
    let (status, body) = relay.query(ALPHA, &agent, Some(&agent_bearer)).await;
    assert_eq!(status, StatusCode::OK, "Agent HTTP query: {body}");
    assert!(serde_json::from_str::<Value>(&body).unwrap().is_array());

    let (mut agent_ws, reply) = relay
        .ws_auth(ALPHA, &agent, Some(&agent_bearer))
        .await
        .expect("Agent WS upgrade");
    assert_eq!(reply[2], true, "Agent WS NIP-42 AUTH: {reply}");
    assert_ws_eose(&mut agent_ws, "agent-sub").await;

    // 4. Key-pairing mismatch: intruder presenting Person's valid JWT denies 403 authorization denied.
    let (status, body) = relay.query(ALPHA, &intruder, Some(&person_bearer)).await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::FORBIDDEN, "authorization denied\n")
    );
    let (mut bad_ws, reply) = relay
        .ws_auth(ALPHA, &intruder, Some(&person_bearer))
        .await
        .expect("pairing mismatch happens after upgrade");
    assert_eq!(reply, json!(["NOTICE", DENIED_NOTICE]));
    assert_ws_closed_policy(&mut bad_ws, "pairing mismatch").await;

    // 5. Audience isolation: JWT minted for BETA presented to ALPHA denies 403 evidence rejected.
    let wrong_aud_bearer = format!(
        "Bearer {}",
        issuer.mint_person_jwt(&beta_aud, "local-person-1", &person)
    );
    let (status, body) = relay.query(ALPHA, &person, Some(&wrong_aud_bearer)).await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::FORBIDDEN, "evidence rejected\n")
    );
    assert_eq!(
        relay
            .ws_auth(ALPHA, &person, Some(&wrong_aud_bearer))
            .await
            .unwrap_err(),
        StatusCode::FORBIDDEN
    );

    // 6. Forged signature (unrelated P-256 key) denies 403 evidence rejected.
    let forged_bearer = format!(
        "Bearer {}",
        LocalJwksIssuer::mint_with_unrelated_key(&alpha_aud, "local-person-1", &person)
    );
    let (status, body) = relay.query(ALPHA, &person, Some(&forged_bearer)).await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::FORBIDDEN, "evidence rejected\n")
    );
    assert_eq!(
        relay
            .ws_auth(ALPHA, &person, Some(&forged_bearer))
            .await
            .unwrap_err(),
        StatusCode::FORBIDDEN
    );

    // 7. Virtual `Nostr <b64>` evidence is rejected on a JWT-only community (default off).
    let now_secs = Timestamp::now().as_secs();
    let virtual_ev = buzz_auth::build_self_virtual_assertion_event(
        &person,
        &alpha_aud,
        now_secs,
        now_secs + 120,
    )
    .expect("build virtual event");
    let virtual_header =
        buzz_auth::encode_virtual_assertion_header(&virtual_ev).expect("encode virtual header");
    let (status, body) = relay.query(ALPHA, &person, Some(&virtual_header)).await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::FORBIDDEN, "evidence rejected\n")
    );
    assert_eq!(
        relay
            .ws_auth(ALPHA, &person, Some(&virtual_header))
            .await
            .unwrap_err(),
        StatusCode::FORBIDDEN
    );

    // 8. Existing external-issuer command disconnect closes both Person's socket
    //    and the owned Agent's socket, and blocks subsequent HTTP reuse.
    let cmd_jwt = issuer.mint_disconnect_jwt(&person);
    let (status, body) = relay.disconnect(&cmd_jwt, &person).await;
    assert_eq!(status, StatusCode::OK, "JWT disconnect command: {body}");

    assert_ws_closed_policy(&mut person_ws, "disconnected person WS").await;
    assert_ws_closed_policy(&mut agent_ws, "disconnected owned agent WS").await;

    let (status, body) = relay.query(ALPHA, &person, Some(&person_bearer)).await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::FORBIDDEN, "authorization denied\n")
    );
    let (status, body) = relay.query(ALPHA, &agent, Some(&agent_bearer)).await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::FORBIDDEN, "authorization denied\n")
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn virtual_grant_removal_fences_virtual_sessions_while_external_jwt_person_and_agent_sockets_survive(
) {
    let mixed = seed_community(MIXED).await;
    let mixed_aud = format!("https://{MIXED}");

    let issuer = LocalJwksIssuer::start().await;
    let communities_env = json!([{
        "canonical_uri": mixed_aud,
        "authorized_issuers": [ISSUER],
    }])
    .to_string();
    let relay = LiveRelay::start(&issuer.issuer_env_json(), &communities_env);
    assert!(
        issuer.fetches.load(Ordering::SeqCst) >= 1,
        "relay must warm JWKS from the local loopback mesh server"
    );

    let principal = Keys::generate();
    let agent = Keys::generate();

    // 1. Operator enables virtual allowlist on MIXED and community owner grants `principal`.
    relay.set_allowlist_enabled(&mixed, true).await;
    relay.edit_allowlist_key(&mixed, ADD_KIND, &principal).await;

    // 2. Open external JWT Person and Agent sockets (both reach EOSE).
    let person_bearer = format!(
        "Bearer {}",
        issuer.mint_person_jwt(&mixed_aud, "mixed-person-1", &principal)
    );
    let agent_bearer = format!(
        "Bearer {}",
        issuer.mint_agent_jwt(&mixed_aud, "mixed-agent-1", &agent, &principal)
    );

    let (mut jwt_person_ws, reply) = relay
        .ws_auth(MIXED, &principal, Some(&person_bearer))
        .await
        .expect("JWT Person WS upgrade");
    assert_eq!(reply[2], true, "JWT Person WS AUTH: {reply}");
    assert_ws_eose(&mut jwt_person_ws, "jwt-person-initial").await;

    let (mut jwt_agent_ws, reply) = relay
        .ws_auth(MIXED, &agent, Some(&agent_bearer))
        .await
        .expect("JWT Agent WS upgrade");
    assert_eq!(reply[2], true, "JWT Agent WS AUTH: {reply}");
    assert_ws_eose(&mut jwt_agent_ws, "jwt-agent-initial").await;

    // 3. Open virtual self-Client and delegated-Agent sockets for the SAME principal (both reach EOSE).
    let now_secs = Timestamp::now().as_secs();
    let virtual_self_ev = buzz_auth::build_self_virtual_assertion_event(
        &principal,
        &mixed_aud,
        now_secs,
        now_secs + 180,
    )
    .expect("build virtual self event");
    let virtual_self_header =
        buzz_auth::encode_virtual_assertion_header(&virtual_self_ev).expect("encode self header");

    let cond = buzz_auth::default_delegation_conditions(now_secs + 180);
    let virtual_agent_ev = buzz_auth::build_delegated_virtual_assertion_event(
        &agent,
        &principal,
        &mixed_aud,
        now_secs,
        now_secs + 180,
        &cond,
    )
    .expect("build virtual delegated event");
    let virtual_agent_header =
        buzz_auth::encode_virtual_assertion_header(&virtual_agent_ev).expect("encode agent header");

    let (mut virtual_client_ws, reply) = relay
        .ws_auth(MIXED, &principal, Some(&virtual_self_header))
        .await
        .expect("virtual Client WS upgrade");
    assert_eq!(reply[2], true, "virtual Client WS AUTH: {reply}");
    assert_ws_eose(&mut virtual_client_ws, "virtual-client-initial").await;

    let (mut virtual_agent_ws, reply) = relay
        .ws_auth(MIXED, &agent, Some(&virtual_agent_header))
        .await
        .expect("virtual Agent WS upgrade");
    assert_eq!(reply[2], true, "virtual Agent WS AUTH: {reply}");
    assert_ws_eose(&mut virtual_agent_ws, "virtual-agent-initial").await;

    // 4. Community owner removes `principal` from the virtual allowlist.
    relay
        .edit_allowlist_key(&mixed, REMOVE_KIND, &principal)
        .await;

    // 5. Both virtual sessions are fenced and subsequent virtual HTTP requests deny 403.
    assert_ws_fenced_after_virtual_removal(
        &mut virtual_client_ws,
        "virtual-client-after-remove",
        "virtual self-Client socket",
    )
    .await;
    assert_ws_fenced_after_virtual_removal(
        &mut virtual_agent_ws,
        "virtual-agent-after-remove",
        "virtual delegated-Agent socket",
    )
    .await;

    let (status, body) = relay
        .query(MIXED, &principal, Some(&virtual_self_header))
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "removed virtual Client HTTP must deny: {body}"
    );
    let (status, body) = relay
        .query(MIXED, &agent, Some(&virtual_agent_header))
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "removed virtual Agent HTTP must deny: {body}"
    );

    // 6. Both external JWT sockets (Person and Agent) MUST survive virtual removal
    //    and reach EOSE on fresh REQs, and external JWT HTTP queries MUST still succeed.
    assert_ws_eose(&mut jwt_person_ws, "jwt-person-after-virtual-remove").await;
    assert_ws_eose(&mut jwt_agent_ws, "jwt-agent-after-virtual-remove").await;

    let (status, body) = relay.query(MIXED, &principal, Some(&person_bearer)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "JWT Person HTTP after virtual remove: {body}"
    );
    let (status, body) = relay.query(MIXED, &agent, Some(&agent_bearer)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "JWT Agent HTTP after virtual remove: {body}"
    );

    // 7. External issuer disconnect closes both JWT sockets and denies subsequent JWT HTTP reuse.
    let cmd_jwt = issuer.mint_disconnect_jwt(&principal);
    let (status, body) = relay.disconnect(&cmd_jwt, &principal).await;
    assert_eq!(status, StatusCode::OK, "external JWT disconnect: {body}");

    assert_ws_closed_policy(&mut jwt_person_ws, "external disconnect person WS").await;
    assert_ws_closed_policy(&mut jwt_agent_ws, "external disconnect agent WS").await;

    let (status, body) = relay.query(MIXED, &principal, Some(&person_bearer)).await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::FORBIDDEN, "authorization denied\n")
    );
    let (status, body) = relay.query(MIXED, &agent, Some(&agent_bearer)).await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::FORBIDDEN, "authorization denied\n")
    );
}
