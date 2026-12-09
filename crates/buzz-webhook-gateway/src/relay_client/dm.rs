//! Open a recipient-selected DM and retain the channel ID in the relay's acknowledgement.
use super::{
    classify, classify_ok, websocket_origin, NetworkRelayClient, SubmitResult, RESPONSE_LIMIT_BYTES,
};
use crate::config::RelayScheme;
use crate::forwarder::relay_url;
use crate::signer::{Identity, MessageSigner, SignerError};
use buzz_core::dm_recipient::DM_RECIPIENT;
use nostr::{EventBuilder, JsonUtil, Kind, PublicKey, Tag, TagKind, Timestamp};
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;

/// DM routing using the same signer and transport as normal publications.
pub struct RelayDmOpener {
    /// Community relay transport.
    pub client: Arc<NetworkRelayClient>,
    /// Resolves the registered source agent.
    pub signer: Arc<dyn MessageSigner>,
    /// Scheme for the community endpoint.
    pub scheme: RelayScheme,
}

#[derive(Deserialize)]
struct Ack {
    event_id: String,
    accepted: bool,
    message: String,
}

#[derive(Deserialize)]
struct Opened {
    channel_id: Uuid,
    dm_recipient: Option<PublicKey>,
}

fn unavailable() -> SignerError {
    SignerError::Unavailable("DM open acknowledgement unavailable".into())
}
fn rejected() -> SignerError {
    SignerError::Unconfigured("DM recipient or command refused".into())
}

impl RelayDmOpener {
    /// Open the bound agent's DM. Each new command nonce recovers a channel ID
    /// even if the relay processed an earlier command and its acknowledgement was lost.
    pub(crate) async fn open(
        &self,
        host: &str,
        author: PublicKey,
        recipient: PublicKey,
    ) -> Result<Uuid, SignerError> {
        if !self.client.dm_communities.contains(host) {
            return Err(SignerError::Unavailable(
                "DM delivery paused for community".into(),
            ));
        }
        let url = relay_url(self.scheme, host, "events").ok_or_else(rejected)?;
        let (identity, _) = self.signer.poster(Some(author)).await?;
        let nonce = Uuid::new_v4().to_string();
        let created_at = Timestamp::now();
        let event = match &identity {
            Identity::Local(signer) => {
                EventBuilder::new(Kind::Custom(buzz_core::kind::KIND_DM_OPEN as u16), "")
                    .tags([
                        Tag::public_key(recipient),
                        Tag::identifier(&nonce),
                        Tag::custom(TagKind::custom(DM_RECIPIENT), [recipient.to_hex()]),
                    ])
                    .custom_created_at(created_at)
                    .sign(signer)
                    .await
                    .map_err(|_| unavailable())?
            }
            Identity::Remote { custodian, .. } => {
                custodian
                    .sign_dm_open(author, recipient, &nonce, created_at)
                    .await?
            }
        };
        let ack = match &identity {
            Identity::Local(signer) => {
                let (status, body) = self
                    .client
                    .post(
                        &url,
                        event.as_json().into_bytes(),
                        signer,
                        RESPONSE_LIMIT_BYTES + 1,
                    )
                    .await
                    .map_err(|_| unavailable())?;
                if !status.is_success() {
                    return Err(match classify(status, &body) {
                        SubmitResult::Rejected(_) => rejected(),
                        _ => unavailable(),
                    });
                }
                if body.len() > RESPONSE_LIMIT_BYTES {
                    return Err(unavailable());
                }
                serde_json::from_str::<Ack>(&body).map_err(|_| unavailable())?
            }
            Identity::Remote { custodian, .. } => {
                let mut session = custodian
                    .session(&websocket_origin(&url), author)
                    .await
                    .map_err(|_| unavailable())?;
                let ok = session
                    .send_event(event.clone())
                    .await
                    .map_err(|_| unavailable())?;
                Ack {
                    event_id: ok.event_id,
                    accepted: ok.accepted,
                    message: ok.message,
                }
            }
        };
        if ack.event_id != event.id.to_hex() {
            return Err(unavailable());
        }
        if !ack.accepted {
            return Err(match classify_ok(false, ack.message) {
                SubmitResult::Rejected(_) => rejected(),
                _ => unavailable(),
            });
        }
        let response = ack
            .message
            .strip_prefix("response:")
            .ok_or_else(unavailable)?;
        let opened: Opened = serde_json::from_str(response).map_err(|_| unavailable())?;
        // Older relays can open a DM but cannot enforce its audience on publish.
        if opened.dm_recipient != Some(recipient) || opened.channel_id.is_nil() {
            return Err(unavailable());
        }
        Ok(opened.channel_id)
    }
}
