//! Exercise the configured forwarder across both network boundaries and a lost publish acknowledgement.
use super::*;
use crate::relay_client::NetworkRelayClient;
use crate::remote_signer::RemoteSigner;
use crate::store::Registration;
use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use nostr::{EventBuilder, JsonUtil, Kind, Tag, Timestamp};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{
    handshake::server::{Request, Response},
    Message,
};

const CARD: &str = r#"{"schema":"example","version":"1","payload":{}}"#;

#[derive(Clone)]
struct Custodian {
    keys: Keys,
    signs: Arc<AtomicUsize>,
}

fn response(event: Event) -> Value {
    json!({ "event_id": event.id, "event_json": event.as_json() })
}

async fn sign(State(c): State<Custodian>, Json(request): Json<Value>) -> Json<Value> {
    assert_eq!(request["agent_pubkey"], c.keys.public_key().to_hex());
    c.signs.fetch_add(1, Ordering::SeqCst);
    let post = &request["post"];
    let mut event = EventBuilder::new(Kind::Custom(9), post["content"].as_str().unwrap())
        .tags([
            Tag::parse(["h", request["channel_id"].as_str().unwrap()]).unwrap(),
            Tag::parse(["nonce", post["operation_id"].as_str().unwrap()]).unwrap(),
        ])
        .custom_created_at(Timestamp::from_secs(
            request["created_at"].as_u64().unwrap(),
        ));
    if let Some(data) = post["message_data_json"].as_str() {
        event = event.tag(Tag::parse([MESSAGE_DATA_TAG, data]).unwrap());
    }
    Json(json!({"post":response(event.sign_with_keys(&c.keys).unwrap())}))
}

async fn auth(State(c): State<Custodian>, Json(request): Json<Value>) -> Json<Value> {
    assert_eq!(request["agent_pubkey"], c.keys.public_key().to_hex());
    let event = EventBuilder::auth(
        request["challenge"].as_str().unwrap(),
        nostr::RelayUrl::parse(request["community_url"].as_str().unwrap()).unwrap(),
    )
    .sign_with_keys(&c.keys)
    .unwrap();
    Json(response(event))
}

// The handshake callback requires tungstenite's full HTTP error response type.
#[allow(clippy::result_large_err)]
#[tokio::test]
async fn lost_ack_resends_the_journaled_event_with_fresh_admission() {
    const COMMUNITY: &str = "example.org";
    const RELAY_ORIGIN: &str = "wss://example.org/";
    let agent = Keys::generate();
    let author = agent.public_key();
    let registration = Registration {
        agent: author,
        owner: Keys::generate().public_key(),
        secret: Some(vec![1]),
    };
    let (store, key) = seed_message(COMMUNITY, Some(registration), Some(CARD)).await;
    let (custody, relay) = tokio::try_join!(
        TcpListener::bind("127.0.0.1:0"),
        TcpListener::bind("127.0.0.1:0")
    )
    .unwrap();
    let base = Url::parse(&format!("http://{}/", custody.local_addr().unwrap())).unwrap();
    let relay_addr = relay.local_addr().unwrap().to_string().parse().unwrap();
    let signs = Arc::new(AtomicUsize::new(0));
    let assertions = Arc::new(AtomicUsize::new(0));
    let issued = assertions.clone();
    let api = Router::new()
        .route("/sign-message", post(sign))
        .route(
            "/sign-relay-auth",
            post(move |state, Json(request): Json<Value>| async move {
                assert_eq!(request["community_url"], RELAY_ORIGIN);
                auth(state, Json(request)).await
            }),
        )
        .route(
            "/relay-assertion",
            post(move |Json(request): Json<Value>| {
                let n = issued.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(request["agent_pubkey"], author.to_hex());
                    assert_eq!(request["community_url"], RELAY_ORIGIN);
                    Json(json!({"assertion":format!("token-{n}")}))
                }
            }),
        )
        .with_state(Custodian {
            keys: agent,
            signs: signs.clone(),
        });
    let server = tokio::spawn(async {
        axum::serve(custody, api).await.unwrap();
    });
    let accepted = tokio::spawn(async move {
        let mut events = Vec::new();
        for attempt in 0..2 {
            let (stream, _) = relay.accept().await.unwrap();
            let mut ws =
                tokio_tungstenite::accept_hdr_async(stream, |req: &Request, res: Response| {
                    assert_eq!(req.headers()["host"], COMMUNITY);
                    assert_eq!(
                        req.headers()["nostr-federated-identity"],
                        format!("Bearer token-{attempt}")
                    );
                    Ok(res)
                })
                .await
                .unwrap();
            let challenge = format!("challenge-{attempt}");
            ws.send(Message::text(json!(["AUTH", challenge]).to_string()))
                .await
                .unwrap();
            let frame: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(frame[0], "AUTH");
            let proof: Event = serde_json::from_value(frame[1].clone()).unwrap();
            proof.verify().unwrap();
            assert_eq!(proof.pubkey, author);
            assert!(proof
                .tags
                .iter()
                .any(|tag| tag.as_slice() == ["relay", RELAY_ORIGIN]));
            assert!(proof
                .tags
                .iter()
                .any(|tag| tag.as_slice() == ["challenge", &challenge]));
            // An acknowledgement for a different event cannot settle this AUTH.
            ws.send(Message::text(
                json!(["OK", "00".repeat(32), false, "unrelated"]).to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::text(json!(["OK", proof.id, true, ""]).to_string()))
                .await
                .unwrap();
            let frame: Value =
                serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(frame[0], "EVENT");
            let event: Event = serde_json::from_value(frame[1].clone()).unwrap();
            event.verify().unwrap();
            assert_eq!(event.pubkey, author);
            if attempt == 1 {
                ws.send(Message::text(
                    json!(["OK", event.id, false, "duplicate: already stored"]).to_string(),
                ))
                .await
                .unwrap();
            }
            events.push(event);
        }
        events
    });
    let remote = RemoteSigner::new(base, true)
        .unwrap()
        .with_auth_scheme(Some(RelayScheme::Https))
        .with_relay_ws_connect_addr(Some(relay_addr));
    let signer = GatewayKeySigner::configured(None, Some(remote));
    let mut worker = forwarder(
        store.clone(),
        FakeRelay::new(vec![]),
        Arc::new(signer),
        one_second_later,
    );
    worker.client = Arc::new(crate::relay_client::NetworkRelayClient::new().unwrap());
    worker.scheme = RelayScheme::Http;
    assert_eq!(worker.run_once().await.unwrap(), 1);
    let queued = store.message(&key).unwrap();
    assert_eq!(queued.state, DeliveryState::Queued);
    let saved = queued.signed_event.unwrap();
    assert!(saved
        .tags
        .iter()
        .any(|tag| tag.as_slice() == [MESSAGE_DATA_TAG, CARD]));
    worker.now = || t0() + Duration::seconds(3);
    assert_eq!(worker.run_once().await.unwrap(), 1);
    assert_eq!(store.message(&key).unwrap().state, DeliveryState::Accepted);
    assert_eq!(accepted.await.unwrap(), vec![saved.clone(), saved]);
    assert_eq!(signs.load(Ordering::SeqCst), 1);
    assert_eq!(assertions.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn custody_cannot_add_or_replace_card_data() {
    let keys = Keys::generate();
    let author = keys.public_key();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let api = Router::new()
        .route(
            "/sign-message",
            post(
                |state: State<Custodian>, Json(mut request): Json<Value>| async move {
                    request["post"]["message_data_json"] = json!("{}");
                    sign(state, Json(request)).await
                },
            ),
        )
        .with_state(Custodian {
            keys,
            signs: Arc::new(AtomicUsize::new(0)),
        });
    let server = tokio::spawn(async { axum::serve(listener, api).await.unwrap() });
    let remote = RemoteSigner::new(base, false).unwrap();
    let mut message = claimed(1, Uuid::new_v4());
    for data in [None, Some(CARD.to_owned())] {
        message.data = data;
        assert!(matches!(
            remote.sign_message(author, &message).await,
            Err(SignerError::Unavailable(reason))
                if reason == "custody service returned an invalid response"
        ));
    }
    server.abort();
}

/// Run the first forward attempt against an HTTP custodian with a local fallback
/// key configured. Both refusal and an oversized signature must stop before submit.
async fn first_unsent_attempt(
    keys: Keys,
    data: Option<&str>,
    api: Router,
) -> (Arc<MemoryStore>, MessageKey) {
    let registration = Registration {
        agent: keys.public_key(),
        owner: Keys::generate().public_key(),
        secret: Some(vec![1]),
    };
    let (store, key) = seed_message("localhost", Some(registration), data).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async { axum::serve(listener, api).await.unwrap() });
    let signer =
        GatewayKeySigner::configured(Some(keys), Some(RemoteSigner::new(base, true).unwrap()));
    let relay = FakeRelay::new(vec![SubmitResult::Accepted]);
    let worker = forwarder(
        store.clone(),
        relay.clone(),
        Arc::new(signer),
        one_second_later,
    );
    assert_eq!(worker.run_once().await.unwrap(), 1);
    assert!(relay.seen.lock().unwrap().is_empty());
    server.abort();
    (store, key)
}

#[tokio::test]
async fn oversized_custody_signature_fails_before_journaling_or_sending() {
    let keys = Keys::generate();
    let signs = Arc::new(AtomicUsize::new(0));
    let api = Router::new()
        .route("/sign-message", post(sign))
        .with_state(Custodian {
            keys: keys.clone(),
            signs: signs.clone(),
        });
    // This compact JSON fits the data limit, but its backslashes are escaped
    // again in the signed event's message-data tag.
    let data = serde_json::to_string(&"\\".repeat(128 * 1024 - 1)).unwrap();
    let (store, key) = first_unsent_attempt(keys, Some(&data), api).await;
    let row = store.message(&key).unwrap();
    assert_eq!(signs.load(Ordering::SeqCst), 1);
    assert_eq!(row.state, DeliveryState::Failed);
    assert_eq!(
        row.last_error.as_deref(),
        Some("signed message exceeds 524288 bytes")
    );
    assert!(row.signed_event.is_none());
}

#[tokio::test]
async fn custody_refusals_fail_or_retry_without_falling_back_to_the_local_key() {
    for (status, state) in [
        (StatusCode::FORBIDDEN, DeliveryState::Failed),
        (StatusCode::PAYLOAD_TOO_LARGE, DeliveryState::Failed),
        (StatusCode::SERVICE_UNAVAILABLE, DeliveryState::Queued),
    ] {
        let api = Router::new().route("/sign-message", post(move || async move { status }));
        let (store, key) = first_unsent_attempt(Keys::generate(), None, api).await;
        let row = store.message(&key).unwrap();
        assert_eq!(row.attempts, 1);
        assert_eq!(row.state, state, "{status}");
        assert!(row
            .last_error
            .unwrap()
            .contains(&format!("sign-message returned {}", status.as_u16())));
        assert_eq!(
            row.next_attempt_at,
            (state == DeliveryState::Queued).then(|| next_attempt(1, one_second_later()))
        );
        assert!(row.signed_event.is_none());
    }
}

#[path = "shared_socket.rs"]
mod shared_socket;

#[tokio::test]
async fn ownership_lookup_requests_json_and_preserves_original_origin() {
    let keys = Keys::generate();
    let agent = keys.public_key();
    let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = relay.local_addr().unwrap().port();
    let url = Url::parse(&format!("http://localhost:{port}/query")).unwrap();
    let expected_assertion = format!("ws://localhost:{port}/");
    let expected_auth = expected_assertion.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let assertion_calls = calls.clone();
    let auth_calls = calls.clone();
    let api = Router::new()
        .route(
            "/relay-assertion",
            post(move |headers: HeaderMap, Json(request): Json<Value>| {
                let expected = expected_assertion.clone();
                let calls = assertion_calls.clone();
                async move {
                    assert_eq!(request["community_url"], expected);
                    calls.fetch_add(1, Ordering::SeqCst);
                    if headers
                        .get(header::ACCEPT)
                        .and_then(|value| value.to_str().ok())
                        == Some("application/json")
                    {
                        Json(json!({"assertion": "token"})).into_response()
                    } else {
                        // Protobuf field 1, a five-byte string containing "token".
                        (
                            [(header::CONTENT_TYPE, "application/x-protobuf")],
                            &b"\x0a\x05token"[..],
                        )
                            .into_response()
                    }
                }
            }),
        )
        .route(
            "/sign-relay-auth",
            post(move |state, Json(request): Json<Value>| {
                let expected = expected_auth.clone();
                let calls = auth_calls.clone();
                async move {
                    assert_eq!(request["community_url"], expected);
                    calls.fetch_add(1, Ordering::SeqCst);
                    auth(state, Json(request)).await
                }
            }),
        )
        .with_state(Custodian {
            keys: keys.clone(),
            signs: Arc::default(),
        });
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let profile = EventBuilder::new(Kind::Metadata, "{}")
        .sign_with_keys(&keys)
        .unwrap();
    let expected_profile = profile.clone();
    let filter = json!({"kinds": [0], "authors": [agent], "limit": 1});
    let expected_filter = filter.clone();
    let peer = tokio::spawn(async move {
        let mut socket = shared_socket::admit(&relay).await;
        let frame: Value =
            serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(frame[0], "REQ");
        assert_eq!(frame[2], expected_filter);
        socket
            .send(Message::text(
                json!(["EVENT", frame[1], profile]).to_string(),
            ))
            .await
            .unwrap();
        // Keep the connection open until the client has read the profile.
        socket
    });
    let signer = GatewayKeySigner::configured(None, Some(RemoteSigner::new(base, true).unwrap()));
    let reader = signer.identity(Some(agent)).await.unwrap();
    let received = NetworkRelayClient::new()
        .unwrap()
        .query_one(&url, filter, &reader)
        .await
        .unwrap();
    assert_eq!(received, Some(expected_profile));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    peer.await.unwrap();
    server.abort();
}
