//! Client for operator-provided source-agent custody. Only typed message and relay-auth
//! requests cross this boundary. The deployment authenticates the gateway to the custodian.
mod response;

use crate::{
    config::RelayScheme,
    forwarder::{message_tag, MESSAGE_DATA_TAG},
    lookup_failure::{LookupFailure, Step},
    relay_ws::{shared::SharedSockets, RelaySession},
    signer::SignerError,
    store::{ClaimedMessage, GroupKeyAction},
};
use axum::http::uri::Authority;
use buzz_ws_client::{
    connection::{AUTH_CHALLENGE_TIMEOUT_SECS, AUTH_OK_TIMEOUT_SECS},
    HeaderMap, HeaderValue, NostrWsConnection, RelayMessage, WsClientError,
};
use nostr::{Event, JsonUtil, Kind, PublicKey, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::time::{timeout, timeout_at, Instant};
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(10);
/// A signed message arrives as a JSON string inside JSON, so a byte of its
/// 256 KiB of content or 256 KiB of data can take seven: `\u0001` escaped again.
const MAX_RESPONSE: usize = 4 * 1024 * 1024;

/// A reusable client for a trusted custody service.
#[derive(Clone)]
pub struct RemoteSigner {
    client: reqwest::Client,
    base: Url,
    assertions: bool,
    auth_scheme: Option<RelayScheme>,
    relay_ws_connect_addr: Option<Authority>,
    sockets: SharedSockets,
}

#[derive(Deserialize)]
struct Signed {
    #[serde(alias = "eventId")]
    event_id: String,
    #[serde(alias = "eventJson")]
    event_json: String,
}

impl Signed {
    fn verify(self, author: PublicKey) -> Result<Event, SignerError> {
        let event = Event::from_json(self.event_json).map_err(|_| invalid_response())?;
        if event.id.to_hex() != self.event_id || event.pubkey != author || event.verify().is_err() {
            return Err(invalid_response());
        }
        Ok(event)
    }
}

fn invalid_response() -> SignerError {
    SignerError::Unavailable("custody service returned an invalid response".into())
}

#[derive(Deserialize)]
struct Assertion {
    #[serde(deserialize_with = "bearer_header")]
    assertion: HeaderValue,
}

fn bearer_header<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HeaderValue, D::Error> {
    let token = String::deserialize(deserializer)?;
    if token.is_empty() {
        return Err(serde::de::Error::custom("empty assertion"));
    }
    let mut value =
        HeaderValue::from_str(&format!("Bearer {token}")).map_err(serde::de::Error::custom)?;
    value.set_sensitive(true);
    Ok(value)
}

impl RemoteSigner {
    /// Use a configured service directory. Redirects must never receive signing requests.
    pub fn new(base: Url, assertions: bool) -> Result<Self, reqwest::Error> {
        Ok(Self {
            client: buzz_core::http::client_builder().timeout(TIMEOUT).build()?,
            base,
            assertions,
            auth_scheme: None,
            relay_ws_connect_addr: None,
            sockets: SharedSockets::default(),
        })
    }

    /// Override the scheme used in signer requests and relay authentication.
    pub fn with_auth_scheme(mut self, scheme: Option<RelayScheme>) -> Self {
        self.auth_scheme = scheme;
        self
    }

    /// Dial a trusted private relay address while keeping the public WebSocket URL for auth.
    pub fn with_relay_ws_connect_addr(mut self, addr: Option<Authority>) -> Self {
        self.relay_ws_connect_addr = addr;
        self
    }

    pub(crate) async fn sign_message(
        &self,
        author: PublicKey,
        message: &ClaimedMessage,
    ) -> Result<Event, SignerError> {
        #[derive(Deserialize)]
        struct Response {
            post: Option<Signed>,
            edit: Option<Signed>,
        }
        let root = message
            .follow_up
            .as_ref()
            .map(|f| (f.action, &f.root_event_id));
        let (field, kind, reference) = match root {
            None => ("post", 9, None),
            Some((GroupKeyAction::ReplyInThread, root)) => (
                "post",
                9,
                Some(("root_event_id", vec!["e", root, "", "reply"])),
            ),
            Some((GroupKeyAction::UpdateMessage, root)) => {
                ("edit", 40003, Some(("target_event_id", vec!["e", root])))
            }
        };
        let digest = Sha256::digest(format!("{}:{kind}", message_tag(message)));
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&digest[..16]);
        let operation = uuid::Builder::from_custom_bytes(bytes)
            .into_uuid()
            .to_string();
        let mut payload = json!({ "content": message.content, "operation_id": operation });
        if let Some(data) = &message.data {
            payload["message_data_json"] = json!(data);
        }
        if let Some((key, tags)) = &reference {
            payload[key] = json!(tags[1]);
        }
        let request = json!({
            "agent_pubkey": author,
            "channel_id": message.channel_id,
            "created_at": message.signed_at.timestamp(),
            (field): payload
        });
        let response: Response = self
            .call("sign-message", request)
            .await
            .map_err(response::CallError::sign_message)?;
        let signed = match (field, response.post, response.edit) {
            ("post", Some(post), None) => post,
            ("edit", None, Some(edit)) => edit,
            _ => return Err(invalid_response()),
        };
        let event = signed.verify(author)?;
        // Distinct outbox rows can render identical content in the same second.
        let hashed_nonce = hex::encode(Sha256::digest(operation.as_bytes()));
        let nonce_matches =
            one_tag(&event, "nonce", &operation) || one_tag(&event, "nonce", &hashed_nonce);
        let channel = message.channel_id.to_string();
        let mut refs = event
            .tags
            .iter()
            .filter(|t| t.as_slice()[0] == "e")
            .map(|t| t.as_slice());
        let reference_matches = match reference {
            Some((_, expected)) => refs.next().is_some_and(|tag| tag == expected.as_slice()),
            None => true,
        };
        let data_matches = match &message.data {
            Some(data) => one_tag(&event, MESSAGE_DATA_TAG, data),
            None => !event
                .tags
                .iter()
                .any(|tag| tag.as_slice()[0] == MESSAGE_DATA_TAG),
        };
        if event.kind.as_u16() != kind
            || event.created_at.as_secs() != message.signed_at.timestamp() as u64
            || event.content != message.content
            || !one_tag(&event, "h", &channel)
            || !nonce_matches
            || !reference_matches
            || !data_matches
            || refs.next().is_some()
            || event.tags.iter().any(|t| {
                !matches!(
                    t.as_slice()[0].as_str(),
                    "h" | "nonce" | "e" | "auth" | MESSAGE_DATA_TAG
                )
            })
        {
            return Err(invalid_response());
        }
        Ok(event)
    }

    pub(crate) async fn session(
        &self,
        url: &str,
        agent: PublicKey,
    ) -> Result<RelaySession, WsClientError> {
        Ok(RelaySession::shared(
            self.sockets
                .session(self, url, agent)
                .await
                .map_err(|_| WsClientError::ConnectionClosed)?,
        ))
    }

    pub(crate) async fn connect(
        &self,
        origin: &str,
        agent: PublicKey,
    ) -> Result<NostrWsConnection, LookupFailure> {
        let auth_origin = match self.auth_scheme {
            Some(RelayScheme::Https) => origin
                .strip_prefix("ws://")
                .map(|host| format!("wss://{host}"))
                .unwrap_or_else(|| origin.to_owned()),
            _ => origin.to_owned(),
        };
        let mut headers = HeaderMap::new();
        if self.assertions {
            let token: Assertion = self
                .call(
                    "relay-assertion",
                    json!({"agent_pubkey":agent,"community_url":auth_origin}),
                )
                .await
                .map_err(|e| e.lookup(Step::RequestAssertion, Step::DecodeAssertion))?;
            headers.insert("nostr-federated-identity", token.assertion);
        }
        // Keep a single budget for both opening the socket and authenticating it.
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut connection = timeout_at(deadline, async {
            match &self.relay_ws_connect_addr {
                Some(addr) => {
                    NostrWsConnection::connect_to_addr(origin, addr.as_str(), headers).await
                }
                None => NostrWsConnection::connect_with_headers(origin, headers).await,
            }
        })
        .await
        .map_err(|_| Step::OpenWebSocket.failed("timeout"))?
        .map_err(|e| Step::OpenWebSocket.websocket(e))?;
        // No subscriptions or publishes are active on this fresh socket.
        let challenge_wait = Duration::from_secs(AUTH_CHALLENGE_TIMEOUT_SECS);
        let challenge = timeout_at(deadline.min(Instant::now() + challenge_wait), async {
            loop {
                if let RelayMessage::Auth { challenge } = connection
                    .next_event(challenge_wait)
                    .await
                    .map_err(|e| Step::Authenticate.websocket(e))?
                {
                    if challenge.len() > 1024 {
                        return Err(Step::Authenticate.failed("invalid_challenge"));
                    }
                    return Ok(challenge);
                }
            }
        })
        .await
        .map_err(|_| Step::Authenticate.failed("timeout"))??;
        let auth = timeout_at(
            deadline,
            self.sign_challenge(&auth_origin, agent, challenge),
        )
        .await
        .map_err(|_| Step::SignRelayAuth.failed("timeout"))??;
        let event_id = auth.id.to_hex();
        let ack_wait = Duration::from_secs(AUTH_OK_TIMEOUT_SECS);
        timeout_at(deadline.min(Instant::now() + ack_wait), async {
            connection
                .send_raw(&json!(["AUTH", auth]))
                .await
                .map_err(|e| Step::Authenticate.websocket(e))?;
            loop {
                match connection
                    .next_event(ack_wait)
                    .await
                    .map_err(|e| Step::Authenticate.websocket(e))?
                {
                    RelayMessage::Ok(ok) if ok.event_id == event_id => {
                        if !ok.accepted {
                            return Err(Step::Authenticate.failed("rejected"));
                        }
                        return Ok(());
                    }
                    _ => continue,
                }
            }
        })
        .await
        .map_err(|_| Step::Authenticate.failed("timeout"))??;
        Ok(connection)
    }

    async fn sign_challenge(
        &self,
        origin: &str,
        agent: PublicKey,
        challenge: String,
    ) -> Result<Event, LookupFailure> {
        let request =
            json!({ "agent_pubkey": agent, "community_url": origin, "challenge": challenge });
        let signed: Signed = self
            .call("sign-relay-auth", request)
            .await
            .map_err(|e| e.lookup(Step::SignRelayAuth, Step::SignRelayAuth))?;
        let event = signed
            .verify(agent)
            .map_err(|_| Step::SignRelayAuth.failed("invalid_event"))?;
        if event.kind != Kind::Authentication
            || !event.content.is_empty()
            || !one_tag(&event, "relay", origin)
            || !one_tag(&event, "challenge", &challenge)
        {
            return Err(Step::SignRelayAuth.failed("invalid_event"));
        }
        Ok(event)
    }

    /// Read a finite single-result query using the same admission as publication.
    pub(crate) async fn query(
        &self,
        url: &str,
        agent: PublicKey,
        filter: Value,
    ) -> Result<Option<Event>, LookupFailure> {
        let mut session = RelaySession::shared(self.sockets.session(self, url, agent).await?);
        timeout(TIMEOUT, async {
            let id = Uuid::new_v4().to_string();
            session
                .request(&id, vec![filter])
                .await
                .map_err(|e| Step::QueryProfile.websocket(e))?;
            loop {
                match session
                    .next(TIMEOUT)
                    .await
                    .map_err(|e| Step::QueryProfile.websocket(e))?
                {
                    RelayMessage::Event {
                        subscription_id,
                        event,
                    } if subscription_id == id => {
                        if event.pubkey != agent || event.verify().is_err() {
                            return Err(Step::QueryProfile.failed("invalid_event"));
                        }
                        return Ok(Some(*event));
                    }
                    RelayMessage::Eose { subscription_id } if subscription_id == id => {
                        return Ok(None)
                    }
                    RelayMessage::Closed {
                        subscription_id, ..
                    } if subscription_id == id => {
                        return Err(Step::QueryProfile.failed("subscription_closed"))
                    }
                    RelayMessage::Notice { .. } => return Err(Step::QueryProfile.failed("notice")),
                    _ => {}
                }
            }
        })
        .await
        .map_err(|_| Step::QueryProfile.failed("timeout"))?
    }
}

fn one_tag(event: &Event, name: &str, value: &str) -> bool {
    let mut tags = event
        .tags
        .iter()
        .map(|t| t.as_slice())
        .filter(|t| t[0] == name);
    tags.next().is_some_and(|t| t == [name, value]) && tags.next().is_none()
}
