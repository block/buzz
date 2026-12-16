//! Outbound submission of signed events to a community relay.
//!
//! ```text
//! local key:
//! forwarder ──POST {scheme}://{community_host}/events──▶ relay
//!            Authorization: Nostr <NIP-98 event signed by the message author>
//!            body: the signed channel message or edit
//!
//! forwarder ──POST {scheme}://{community_host}/query───▶ relay
//!            body: [{"ids": [...], "kinds": [9, 40003], "#h": [channel]}]
//!            (did an earlier send land before its timestamp expired?)
//!
//! custodian:
//! forwarder ──WebSocket admitted as the agent──▶ relay
//!            EVENT for a submission, REQ for the same lookup
//! ```
//!
//! Every answer the relay can give maps onto one of three outcomes the
//! forwarder acts on: accept the message, fail it for good, or retry later.
pub mod dm;
use crate::{config::RelayScheme, signer::Identity};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use nostr::hashes::{sha256::Hash as Sha256Hash, Hash};
use nostr::nips::nip98::HttpData;
use nostr::nips::nip98::HttpMethod;
use nostr::{Event, EventBuilder, JsonUtil, NostrSigner, Tag, Url};
use reqwest::StatusCode;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// Seam between the forwarder and the relay transport.
#[async_trait]
pub trait RelayClient: Send + Sync {
    /// Check the posting agent's membership of one destination on its community relay.
    async fn is_member(
        &self,
        url: &Url,
        channel: Uuid,
        agent: nostr::PublicKey,
        author: &Identity,
    ) -> Result<bool, String>;

    /// Submit one signed event to the relay's `/events` endpoint at `url` as
    /// `author` (the event's author), and classify the relay's answer.
    async fn submit(&self, url: &Url, event: &Event, author: &Identity) -> SubmitResult;

    /// Ask the relay's `/query` endpoint at `url` whether the channel holds
    /// any of the requested events `ids`, reading as `author`.
    async fn find(
        &self,
        url: &Url,
        ids: &[String],
        channel_id: Uuid,
        author: &Identity,
    ) -> LookupResult;
}

/// How the relay answered a lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupResult {
    /// The relay holds this one of the requested events.
    Found(String),
    /// The relay holds none of them.
    Missing,
    /// The relay refused the lookup and will keep refusing it.
    Rejected(String),
    /// Transient failure; worth another attempt later.
    Retry(String),
}

/// How the relay answered a submission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitResult {
    /// The relay stored the event, or already had it.
    Accepted,
    /// The relay rejected the event and will keep rejecting it.
    Rejected(String),
    /// Transient failure; worth another attempt later.
    Retry(String),
}

const RESPONSE_LIMIT_BYTES: usize = 4096;
/// A lookup returns at most two events, each of which the relay accepted in a
/// request body of at most 1 MiB.
const LOOKUP_RESPONSE_LIMIT_BYTES: usize = 2 * 1024 * 1024 + 1024;
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(10);

/// [`RelayClient`] over HTTP with NIP-98 request signing for the local key,
/// and over an admitted WebSocket for an agent in custody.
pub struct NetworkRelayClient {
    dm_communities: std::collections::HashSet<String>,
    client: reqwest::Client,
    auth_scheme: Option<RelayScheme>,
}

/// Why a signed POST produced no relay answer.
enum PostError {
    Signing(String),
    Transport(String),
}

impl NetworkRelayClient {
    /// Build a client; each request brings its own identity.
    pub fn new() -> Result<Self, reqwest::Error> {
        let client = buzz_core::http::client_builder()
            .timeout(SUBMIT_TIMEOUT)
            .build()?;
        Ok(Self {
            client,
            auth_scheme: None,
            dm_communities: Default::default(),
        })
    }

    /// Override the scheme used for signed relay addresses.
    pub fn with_auth_scheme(mut self, scheme: Option<RelayScheme>) -> Self {
        self.auth_scheme = scheme;
        self
    }

    /// Enable DM commands and guarded posts only for fully upgraded communities.
    pub fn with_dm_communities(mut self, hosts: std::collections::HashSet<String>) -> Self {
        self.dm_communities = hosts;
        self
    }

    /// POST `body` to `url` with a NIP-98 proof from `signer`, reading at most
    /// `limit` bytes of the answer.
    async fn post(
        &self,
        url: &Url,
        body: Vec<u8>,
        signer: &Arc<dyn NostrSigner>,
        limit: usize,
    ) -> Result<(StatusCode, String), PostError> {
        let mut auth_url = url.clone();
        if let Some(scheme) = self.auth_scheme {
            auth_url
                .set_scheme(scheme.as_str())
                .map_err(|_| PostError::Signing("invalid authentication scheme".into()))?;
        }
        let proof = authorization(&auth_url, &body, signer)
            .await
            .map_err(PostError::Signing)?;
        let transport = |e: reqwest::Error| PostError::Transport(transport_error(&e));
        let response = self
            .client
            .post(url.clone())
            .header("Authorization", proof)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(transport)?;
        let status = response.status();
        let text = bounded_body(response, limit).await.map_err(transport)?;
        Ok((status, text))
    }

    /// Read the one event matching `filter` from the relay's `/query` endpoint
    /// at `url`, as `reader`. Any answer other than zero or one event is an error.
    pub(crate) async fn query_one(
        &self,
        url: &Url,
        filter: serde_json::Value,
        reader: &Identity,
    ) -> Result<Option<Event>, String> {
        let signer = match reader {
            Identity::Local(signer) => signer,
            Identity::Remote { custodian, agent } => {
                return custodian
                    .query(&websocket_origin(url), *agent, filter)
                    .await
                    .map_err(|_| "relay session or query unavailable".to_owned())
            }
        };
        let body = serde_json::json!([filter]).to_string().into_bytes();
        let (status, text) = self
            .post(url, body, signer, LOOKUP_RESPONSE_LIMIT_BYTES + 1)
            .await
            .map_err(|(PostError::Signing(e) | PostError::Transport(e))| e)?;
        if status != StatusCode::OK {
            return Err(format!("relay answered the query with {}", status.as_u16()));
        }
        if text.len() > LOOKUP_RESPONSE_LIMIT_BYTES {
            return Err("relay returned an oversized query result".to_owned());
        }
        let mut events: Vec<Event> = serde_json::from_str(&text)
            .map_err(|_| "relay returned an unreadable query result".to_owned())?;
        if events.len() > 1 {
            return Err("relay returned more than one event".to_owned());
        }
        Ok(events.pop())
    }
}

async fn authorization(
    url: &Url,
    body: &[u8],
    signer: &Arc<dyn NostrSigner>,
) -> Result<String, String> {
    // The relay consumes event IDs. Identical reads within a second need distinct proofs.
    let data = HttpData::new(url.clone(), HttpMethod::POST).payload(Sha256Hash::hash(body));
    let event = EventBuilder::http_auth(data)
        .tag(Tag::identifier(Uuid::new_v4().to_string()))
        .sign(signer)
        .await
        .map_err(|e| format!("sign request: {e}"))?;
    Ok(format!("Nostr {}", STANDARD.encode(event.as_json())))
}

/// Classify the relay's `OK` answer to an `EVENT` sent over a WebSocket.
fn classify_ok(accepted: bool, message: String) -> SubmitResult {
    if accepted || message.starts_with("duplicate:") {
        SubmitResult::Accepted
    } else if message.starts_with("error:") || message.starts_with("rate-limited:") {
        SubmitResult::Retry(message)
    } else {
        SubmitResult::Rejected(message)
    }
}

#[async_trait]
impl RelayClient for NetworkRelayClient {
    async fn is_member(
        &self,
        url: &Url,
        channel: Uuid,
        agent: nostr::PublicKey,
        author: &Identity,
    ) -> Result<bool, String> {
        let filter = serde_json::json!({"kinds":[buzz_core::kind::KIND_NIP29_GROUP_MEMBERS],"#d":[channel],"#p":[agent]});
        let count = match author {
            Identity::Remote { custodian, .. } => custodian
                .count(&websocket_origin(url), agent, filter)
                .await
                .map_err(|_| "relay membership count unavailable".to_owned())?,
            Identity::Local(signer) => {
                #[derive(Deserialize)]
                struct Count {
                    count: u64,
                }
                let body = serde_json::json!([filter]).to_string().into_bytes();
                let (status, text) = self
                    .post(url, body, signer, RESPONSE_LIMIT_BYTES)
                    .await
                    .map_err(|(PostError::Signing(e) | PostError::Transport(e))| e)?;
                if status != StatusCode::OK {
                    return Err(format!(
                        "relay answered membership count with {}",
                        status.as_u16()
                    ));
                }
                serde_json::from_str::<Count>(&text)
                    .map_err(|_| "invalid relay membership count".to_owned())?
                    .count
            }
        };
        Ok(count > 0)
    }

    async fn submit(&self, url: &Url, event: &Event, author: &Identity) -> SubmitResult {
        if event
            .tags
            .iter()
            .any(|t| t.as_slice()[0] == buzz_core::dm_recipient::DM_RECIPIENT)
            && !url
                .host_str()
                .is_some_and(|host| self.dm_communities.contains(host))
        {
            return SubmitResult::Retry("DM delivery paused for community".into());
        }
        match author {
            Identity::Local(signer) => {
                let body = event.as_json().into_bytes();
                match self.post(url, body, signer, RESPONSE_LIMIT_BYTES).await {
                    Ok((status, text)) => classify(status, &text),
                    Err(PostError::Signing(e)) => SubmitResult::Rejected(e),
                    Err(PostError::Transport(e)) => SubmitResult::Retry(e),
                }
            }
            Identity::Remote { custodian, agent } => {
                let sent = async {
                    let mut session = custodian.session(&websocket_origin(url), *agent).await?;
                    session.send_event(event.clone()).await
                };
                match sent.await {
                    Ok(ok) => classify_ok(ok.accepted, ok.message),
                    Err(_) => {
                        SubmitResult::Retry("relay session or publication unavailable".into())
                    }
                }
            }
        }
    }

    async fn find(
        &self,
        url: &Url,
        ids: &[String],
        channel_id: Uuid,
        author: &Identity,
    ) -> LookupResult {
        let mut filter = serde_json::json!({
            "ids": ids,
            "kinds": [9, 40003],
            "#h": [channel_id.to_string()],
            "limit": ids.len(),
        });
        match author {
            Identity::Local(signer) => {
                let body = serde_json::json!([filter]).to_string().into_bytes();
                match self
                    .post(url, body, signer, LOOKUP_RESPONSE_LIMIT_BYTES)
                    .await
                {
                    Ok((status, text)) => classify_lookup(status, &text, ids),
                    Err(PostError::Signing(e)) => LookupResult::Rejected(e),
                    Err(PostError::Transport(e)) => LookupResult::Retry(e),
                }
            }
            Identity::Remote { agent, .. } => {
                // A custody read returns one event, and only the agent's own.
                filter["authors"] = serde_json::json!([agent]);
                filter["limit"] = 1.into();
                match self.query_one(url, filter, author).await {
                    Ok(Some(event)) if ids.contains(&event.id.to_hex()) => {
                        LookupResult::Found(event.id.to_hex())
                    }
                    Ok(Some(_)) => LookupResult::Retry("relay returned another event".into()),
                    Ok(None) => LookupResult::Missing,
                    Err(error) => LookupResult::Retry(error),
                }
            }
        }
    }
}

/// Map a relay's answer to a lookup onto a forwarder outcome.
pub fn classify_lookup(status: StatusCode, body: &str, ids: &[String]) -> LookupResult {
    if status == StatusCode::OK {
        let Ok(events) = serde_json::from_str::<Vec<serde_json::Value>>(body) else {
            return LookupResult::Retry("relay returned an unreadable query result".to_owned());
        };
        return events
            .iter()
            .filter_map(|event| event.get("id").and_then(serde_json::Value::as_str))
            .find(|id| ids.iter().any(|wanted| wanted == id))
            .map_or(LookupResult::Missing, |id| {
                LookupResult::Found(id.to_owned())
            });
    }
    match classify(status, body) {
        SubmitResult::Retry(message) => LookupResult::Retry(message),
        SubmitResult::Rejected(message) => LookupResult::Rejected(message),
        SubmitResult::Accepted => {
            LookupResult::Rejected(format!("relay answered the query with {}", status.as_u16()))
        }
    }
}

/// The WebSocket origin of the relay that serves the HTTP endpoint `url`.
fn websocket_origin(url: &Url) -> String {
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    }
}

fn transport_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "relay request timed out".to_owned()
    } else if error.is_connect() {
        "relay connection failed".to_owned()
    } else {
        "relay request failed".to_owned()
    }
}

pub(crate) async fn bounded_body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<String, reqwest::Error> {
    let mut bytes = Vec::new();
    while bytes.len() < limit {
        let Some(chunk) = response.chunk().await? else {
            break;
        };
        let room = limit - bytes.len();
        bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Deserialize)]
struct SubmitResponse {
    accepted: Option<bool>,
    message: Option<String>,
    error: Option<String>,
}

/// Map a relay response onto a forwarder outcome. Success statuses still carry
/// an `accepted` flag because the relay reports a stored duplicate as not
/// accepted; a duplicate means an earlier attempt already landed.
pub fn classify(status: StatusCode, body: &str) -> SubmitResult {
    let parsed: Option<SubmitResponse> = serde_json::from_str(body).ok();
    let message = parsed
        .as_ref()
        .and_then(|p| p.message.clone().or_else(|| p.error.clone()))
        .unwrap_or_else(|| format!("relay returned {}", status.as_u16()));
    match status {
        StatusCode::OK | StatusCode::ACCEPTED => match parsed.as_ref().and_then(|p| p.accepted) {
            Some(false) if !message.to_ascii_lowercase().contains("duplicate") => {
                SubmitResult::Rejected(message)
            }
            _ => SubmitResult::Accepted,
        },
        StatusCode::CONFLICT => SubmitResult::Accepted,
        StatusCode::BAD_REQUEST
        | StatusCode::UNAUTHORIZED
        | StatusCode::FORBIDDEN
        | StatusCode::NOT_FOUND => SubmitResult::Rejected(message),
        s if s == StatusCode::TOO_MANY_REQUESTS || s.is_server_error() => {
            SubmitResult::Retry(message)
        }
        _ => SubmitResult::Rejected(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, http::HeaderMap, routing::post, Json, Router};
    use nostr::nips::nip98::verify_auth_header;
    use nostr::{EventBuilder, Keys, Kind, Timestamp};
    use std::sync::Mutex;

    #[test]
    fn classify_maps_relay_statuses() {
        let ok = r#"{"event_id":"ab","accepted":true,"message":""}"#;
        let dup =
            r#"{"event_id":"ab","accepted":false,"message":"duplicate: already have this event"}"#;
        let bad = r#"{"event_id":"ab","accepted":false,"message":"invalid: bad tag"}"#;
        assert_eq!(classify(StatusCode::OK, ok), SubmitResult::Accepted);
        assert_eq!(classify(StatusCode::OK, dup), SubmitResult::Accepted);
        assert_eq!(classify(StatusCode::OK, ""), SubmitResult::Accepted);
        assert_eq!(
            classify(StatusCode::OK, bad),
            SubmitResult::Rejected("invalid: bad tag".to_owned())
        );
        assert_eq!(classify(StatusCode::CONFLICT, ""), SubmitResult::Accepted);
        assert_eq!(
            classify(StatusCode::BAD_REQUEST, r#"{"error":"rejected"}"#),
            SubmitResult::Rejected("rejected".to_owned())
        );
        assert!(matches!(
            classify(StatusCode::FORBIDDEN, "nope"),
            SubmitResult::Rejected(m) if m == "relay returned 403"
        ));
        assert!(matches!(
            classify(StatusCode::TOO_MANY_REQUESTS, ""),
            SubmitResult::Retry(_)
        ));
        assert!(matches!(
            classify(StatusCode::BAD_GATEWAY, ""),
            SubmitResult::Retry(_)
        ));
        assert!(matches!(
            classify(StatusCode::IM_A_TEAPOT, ""),
            SubmitResult::Rejected(_)
        ));

        let ids = ["aa".to_owned(), "bb".to_owned()];
        let lookups = [
            (
                StatusCode::OK,
                r#"[{"id":"bb","kind":9}]"#,
                LookupResult::Found("bb".to_owned()),
            ),
            (
                StatusCode::OK,
                r#"[{"id":"cc","kind":9}]"#,
                LookupResult::Missing,
            ),
            (StatusCode::OK, "[]", LookupResult::Missing),
        ];
        for (status, body, want) in lookups {
            assert_eq!(classify_lookup(status, body, &ids), want, "{body}");
        }
        assert!(matches!(
            classify_lookup(StatusCode::OK, r#"{"changes":[]}"#, &ids),
            LookupResult::Retry(_)
        ));
        assert!(matches!(
            classify_lookup(StatusCode::SERVICE_UNAVAILABLE, "", &ids),
            LookupResult::Retry(_)
        ));
        assert!(matches!(
            classify_lookup(StatusCode::FORBIDDEN, "", &ids),
            LookupResult::Rejected(_)
        ));
    }

    type Request = (HeaderMap, Vec<u8>);

    #[derive(Clone)]
    struct Seen {
        relay_pubkey: nostr::PublicKey,
        requests: Arc<Mutex<Vec<Request>>>,
    }

    async fn relay(
        State(seen): State<Seen>,
        headers: HeaderMap,
        body: axum::body::Bytes,
    ) -> Json<serde_json::Value> {
        seen.requests.lock().unwrap().push((headers, body.to_vec()));
        Json(serde_json::json!({"event_id": "x", "accepted": true, "message": ""}))
    }

    #[tokio::test]
    async fn http_client_posts_signed_request() {
        let gateway = Keys::generate();
        let seen = Seen {
            relay_pubkey: gateway.public_key(),
            requests: Arc::default(),
        };
        let app = Router::new()
            .route("/events", post(relay))
            .route("/query", post(|State(seen): State<Seen>, headers: HeaderMap, body: axum::body::Bytes| async move {
                seen.requests.lock().unwrap().push((headers, body.to_vec()));
                Json(serde_json::json!([]))
            }))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let event = EventBuilder::new(Kind::Custom(9), "hi")
            .sign_with_keys(&gateway)
            .unwrap();
        let url = Url::parse(&format!("http://{addr}/events")).unwrap();
        let client = NetworkRelayClient::new()
            .unwrap()
            .with_auth_scheme(Some(RelayScheme::Https));
        let signer = Identity::Local(Arc::new(gateway.clone()));
        assert_eq!(
            client.submit(&url, &event, &signer).await,
            SubmitResult::Accepted
        );
        let query = Url::parse(&format!("http://{addr}/query")).unwrap();
        assert_eq!(
            client
                .find(&query, &[event.id.to_hex()], Uuid::new_v4(), &signer)
                .await,
            LookupResult::Missing
        );
        server.abort();

        let requests = seen.requests.lock().unwrap();
        let (query_headers, query_body) = &requests[1];
        let mut signed_query = query.clone();
        signed_query.set_scheme("https").unwrap();
        let query_auth = query_headers["authorization"].to_str().unwrap();
        assert!(verify_auth_header(
            query_auth,
            &signed_query,
            HttpMethod::POST,
            Timestamp::now(),
            Some(query_body)
        )
        .is_ok());
        assert!(verify_auth_header(
            query_auth,
            &query,
            HttpMethod::POST,
            Timestamp::now(),
            Some(query_body)
        )
        .is_err());
        let (headers, body) = &requests[0];
        assert_eq!(Event::from_json(body).unwrap().id, event.id);
        assert_eq!(headers["content-type"], "application/json");
        let auth = headers["authorization"].to_str().unwrap();
        let mut auth_url = url.clone();
        auth_url.set_scheme("https").unwrap();
        let signer = verify_auth_header(
            auth,
            &auth_url,
            HttpMethod::POST,
            Timestamp::now(),
            Some(body),
        )
        .unwrap();
        assert!(
            verify_auth_header(auth, &url, HttpMethod::POST, Timestamp::now(), Some(body)).is_err()
        );
        assert_eq!(signer, seen.relay_pubkey);
        assert!(verify_auth_header(
            auth,
            &url,
            HttpMethod::POST,
            Timestamp::now(),
            Some(b"tampered")
        )
        .is_err());
    }

    #[tokio::test]
    async fn unreachable_relay_is_a_retry() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Custom(9), "hi")
            .sign_with_keys(&keys)
            .unwrap();
        let url = Url::parse(&format!("http://{addr}/events")).unwrap();
        let client = NetworkRelayClient::new().unwrap();
        let signer = Identity::Local(Arc::new(keys));
        assert!(matches!(
            client.submit(&url, &event, &signer).await,
            SubmitResult::Retry(_)
        ));
    }
}
