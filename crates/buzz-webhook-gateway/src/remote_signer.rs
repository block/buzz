//! Client for operator-provided source-agent custody. Only typed message and relay-auth
//! requests cross this boundary. The deployment authenticates the gateway to the custodian.
use crate::{
    config::RelayScheme,
    forwarder::{message_tag, MESSAGE_DATA_TAG},
    metrics::{record_mentions, MentionOutcome},
    relay_client::bounded_body,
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
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::time::timeout;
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

fn ws_error(error: SignerError) -> WsClientError {
    WsClientError::EventBuilder(error.to_string())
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

    async fn call<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T, SignerError> {
        let url = self.base.join(method).map_err(|_| invalid_response())?;
        let response = self
            .client
            .post(url)
            // A custodian that also offers other encodings must answer in JSON.
            .header(reqwest::header::ACCEPT, "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|_| SignerError::Unavailable("custody service request failed".into()))?;
        let status = response.status();
        if !status.is_success() {
            let msg = format!("custody service {method} returned {}", status.as_u16());
            return Err(match (method, status.as_u16()) {
                (_, 400 | 401 | 403 | 404 | 422) | ("sign-message", 413) => {
                    SignerError::Unconfigured(msg)
                }
                _ => SignerError::Unavailable(msg),
            });
        }
        let body = bounded_body(response, MAX_RESPONSE + 1)
            .await
            .map_err(|_| invalid_response())?;
        if body.len() > MAX_RESPONSE {
            return Err(invalid_response());
        }
        serde_json::from_str(&body).map_err(|_| invalid_response())
    }

    /// Request the NIP-29 self-join for this destination.
    pub(crate) async fn sign_join(
        &self,
        author: PublicKey,
        channel: Uuid,
        created_at: nostr::Timestamp,
    ) -> Result<Event, SignerError> {
        let request = json!({
            "agent_pubkey": author, "channel_id": channel, "created_at": created_at.as_secs()
        });
        let signed: Signed = self.call("sign-join", request).await?;
        let event = signed.verify(author)?;
        if u32::from(event.kind.as_u16()) != buzz_core::kind::KIND_NIP29_JOIN_REQUEST
            || event.created_at != created_at
            || !event.content.is_empty()
            || !one_tag(&event, "h", &channel.to_string())
            || event
                .tags
                .iter()
                .any(|tag| !matches!(tag.as_slice()[0].as_str(), "h" | "auth"))
        {
            return Err(invalid_response());
        }
        Ok(event)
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
        let mentions = message.tagged_mentions();
        if !mentions.is_empty() {
            payload["mention_pubkeys"] = json!(mentions);
        }
        let request = json!({
            "agent_pubkey": author,
            "channel_id": message.channel_id,
            "created_at": message.signed_at.timestamp(),
            (field): payload
        });
        let response: Response = self.call("sign-message", request).await?;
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
        let expected_mentions: Vec<String> = mentions.iter().map(|k| k.to_hex()).collect();
        let signed_mentions: Vec<&str> = event
            .tags
            .iter()
            .map(|t| t.as_slice())
            .filter(|t| t[0] == "p")
            .map(|t| t.get(1).map_or("", String::as_str))
            .collect();
        // A custodian that predates `mention_pubkeys` signs no `p` tag; any
        // tag it does sign must be exactly what was asked for.
        let mentions_match = signed_mentions.is_empty()
            || (signed_mentions.len() == expected_mentions.len()
                && signed_mentions
                    .iter()
                    .zip(&expected_mentions)
                    .all(|(a, b)| a == b)
                && event
                    .tags
                    .iter()
                    .filter(|t| t.as_slice()[0] == "p")
                    .all(|t| t.as_slice().len() == 2));
        let dropped_mentions = signed_mentions.is_empty() && !expected_mentions.is_empty();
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
            || !mentions_match
            || refs.next().is_some()
            || event.tags.iter().any(|t| {
                !matches!(
                    t.as_slice()[0].as_str(),
                    "h" | "nonce" | "e" | "p" | "auth" | MESSAGE_DATA_TAG
                )
            })
        {
            return Err(invalid_response());
        }
        if dropped_mentions {
            record_mentions(MentionOutcome::DroppedBySigner, expected_mentions.len());
            tracing::warn!(
                mentions = expected_mentions.len(),
                "webhook gateway signer returned no p tags; upgrade the custodian to sign mention_pubkeys"
            );
        }
        Ok(event)
    }

    pub(crate) async fn session(
        &self,
        url: &str,
        agent: PublicKey,
    ) -> Result<RelaySession, WsClientError> {
        Ok(RelaySession::shared(
            self.sockets.session(self, url, agent).await?,
        ))
    }

    pub(crate) async fn connect(
        &self,
        origin: &str,
        agent: PublicKey,
    ) -> Result<NostrWsConnection, WsClientError> {
        let auth_origin = match self.auth_scheme {
            Some(RelayScheme::Https) => origin
                .strip_prefix("ws://")
                .map(|host| format!("wss://{host}"))
                .unwrap_or_else(|| origin.to_owned()),
            _ => origin.to_owned(),
        };
        let mut headers = HeaderMap::new();
        if self.assertions {
            #[derive(Deserialize)]
            struct Assertion {
                assertion: String,
            }
            let token: Assertion = self
                .call(
                    "relay-assertion",
                    json!({"agent_pubkey":agent,"community_url":auth_origin}),
                )
                .await
                .map_err(ws_error)?;
            if token.assertion.is_empty() {
                return Err(ws_error(invalid_response()));
            }
            let mut value = HeaderValue::from_str(&format!("Bearer {}", token.assertion))
                .map_err(|_| ws_error(invalid_response()))?;
            value.set_sensitive(true);
            headers.insert("nostr-federated-identity", value);
        }
        timeout(Duration::from_secs(30), async {
            let mut connection = match &self.relay_ws_connect_addr {
                Some(addr) => {
                    NostrWsConnection::connect_to_addr(origin, addr.as_str(), headers).await?
                }
                None => NostrWsConnection::connect_with_headers(origin, headers).await?,
            };
            // No subscriptions or publishes are active on this fresh socket.
            let challenge_wait = Duration::from_secs(AUTH_CHALLENGE_TIMEOUT_SECS);
            let challenge = timeout(challenge_wait, async {
                loop {
                    if let RelayMessage::Auth { challenge } =
                        connection.next_event(challenge_wait).await?
                    {
                        if challenge.len() > 1024 {
                            return Err(WsClientError::AuthFailed(
                                "challenge exceeds 1024 bytes".into(),
                            ));
                        }
                        return Ok(challenge);
                    }
                }
            })
            .await
            .map_err(|_| WsClientError::NoAuthChallenge)??;
            let auth = self.sign_challenge(&auth_origin, agent, challenge).await?;
            let event_id = auth.id.to_hex();
            let ack_wait = Duration::from_secs(AUTH_OK_TIMEOUT_SECS);
            timeout(ack_wait, async {
                connection.send_raw(&json!(["AUTH", auth])).await?;
                loop {
                    match connection.next_event(ack_wait).await? {
                        RelayMessage::Ok(ok) if ok.event_id == event_id => {
                            if !ok.accepted {
                                return Err(WsClientError::AuthFailed(ok.message));
                            }
                            return Ok(());
                        }
                        _ => continue,
                    }
                }
            })
            .await
            .map_err(|_| WsClientError::Timeout)??;
            Ok(connection)
        })
        .await
        .map_err(|_| WsClientError::Timeout)?
    }

    async fn sign_challenge(
        &self,
        origin: &str,
        agent: PublicKey,
        challenge: String,
    ) -> Result<Event, WsClientError> {
        let request =
            json!({ "agent_pubkey": agent, "community_url": origin, "challenge": challenge });
        let signed: Signed = self
            .call("sign-relay-auth", request)
            .await
            .map_err(ws_error)?;
        let event = signed.verify(agent).map_err(ws_error)?;
        if event.kind != Kind::Authentication
            || !event.content.is_empty()
            || !one_tag(&event, "relay", origin)
            || !one_tag(&event, "challenge", &challenge)
        {
            return Err(ws_error(invalid_response()));
        }
        Ok(event)
    }

    /// A targeted NIP-45 count avoids transferring the whole channel roster.
    pub(crate) async fn count(
        &self,
        origin: &str,
        agent: PublicKey,
        filter: Value,
    ) -> Result<u64, WsClientError> {
        let mut session = self.sockets.session(self, origin, agent).await?;
        let id = Uuid::new_v4().to_string();
        session.count(&id, filter)?;
        match timeout(TIMEOUT, session.next())
            .await
            .map_err(|_| WsClientError::Timeout)??
        {
            RelayMessage::Count {
                subscription_id,
                count,
            } if subscription_id == id => Ok(count),
            _ => Err(WsClientError::UnexpectedMessage(
                "relay refused membership count".into(),
            )),
        }
    }

    /// Read a finite single-result query using the same admission as publication.
    pub(crate) async fn query(
        &self,
        url: &str,
        agent: PublicKey,
        filter: Value,
    ) -> Result<Option<Event>, WsClientError> {
        let mut session = self.session(url, agent).await?;
        timeout(TIMEOUT, async {
            let id = Uuid::new_v4().to_string();
            session.request(&id, vec![filter]).await?;
            loop {
                match session.next(TIMEOUT).await? {
                    RelayMessage::Event {
                        subscription_id,
                        event,
                    } if subscription_id == id => {
                        if event.pubkey != agent || event.verify().is_err() {
                            return Err(ws_error(invalid_response()));
                        }
                        return Ok(Some(*event));
                    }
                    RelayMessage::Eose { subscription_id } if subscription_id == id => {
                        return Ok(None)
                    }
                    RelayMessage::Closed {
                        subscription_id, ..
                    } if subscription_id == id => return Err(WsClientError::ConnectionClosed),
                    RelayMessage::Notice { .. } => {
                        return Err(WsClientError::UnexpectedMessage(
                            "relay refused query".into(),
                        ))
                    }
                    _ => {}
                }
            }
        })
        .await
        .map_err(|_| WsClientError::Timeout)?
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
