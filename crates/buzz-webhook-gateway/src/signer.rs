//! Choose the agent responsible for a delivery. A remote custodian signs for
//! bound agents. A local key can sign both the event and its NIP-98 HTTP submission.
use crate::remote_signer::RemoteSigner;
use async_trait::async_trait;
use nostr::{Keys, NostrSigner, PublicKey};
use std::sync::Arc;
use thiserror::Error;

/// Who posts for an integration.
#[derive(Clone)]
pub enum Identity {
    /// The gateway's own key signs.
    Local(Arc<dyn NostrSigner>),
    /// The custody service signs for this agent.
    Remote {
        custodian: RemoteSigner,
        agent: PublicKey,
    },
}

impl Identity {
    pub(crate) async fn sign_join(
        &self,
        channel: uuid::Uuid,
        at: nostr::Timestamp,
    ) -> Result<nostr::Event, SignerError> {
        match self {
            Self::Remote { custodian, agent } => custodian.sign_join(*agent, channel, at).await,
            Self::Local(signer) => buzz_sdk::build_join(channel)
                .map_err(|e| SignerError::Unconfigured(e.to_string()))?
                .custom_created_at(at)
                .sign(signer)
                .await
                .map_err(|e| SignerError::Unavailable(e.to_string())),
        }
    }
}

/// Why no signer is available for a target.
#[derive(Debug, Error)]
pub enum SignerError {
    /// Transient: the message is retried with backoff.
    #[error("signer unavailable: {0}")]
    Unavailable(String),
    /// No identity can ever sign for this target: the message fails.
    #[error("no signer for this target: {0}")]
    Unconfigured(String),
}

/// Resolves the identity that authors an integration's messages and reads
/// its channel subscriptions.
#[async_trait]
pub trait MessageSigner: Send + Sync {
    /// The identity for an integration bound to `bound_agent`, or for an
    /// unbound one.
    async fn identity(&self, bound_agent: Option<PublicKey>) -> Result<Identity, SignerError>;

    /// Resolve the identity and its public key. A signer that is not the
    /// bound agent is refused, so no key posts with another agent's rights.
    async fn poster(
        &self,
        bound_agent: Option<PublicKey>,
    ) -> Result<(Identity, PublicKey), SignerError> {
        let identity = self.identity(bound_agent).await?;
        let key = match &identity {
            Identity::Remote { agent, .. } => *agent,
            Identity::Local(signer) => signer
                .get_public_key()
                .await
                .map_err(|e| SignerError::Unavailable(e.to_string()))?,
        };
        if bound_agent.is_some_and(|bound| bound != key) {
            return Err(SignerError::Unconfigured(
                "signer does not match the registered source-agent".into(),
            ));
        }
        Ok((identity, key))
    }
}

/// Uses remote custody for bound agents when it is configured, and the local key otherwise.
pub struct GatewayKeySigner {
    signer: Option<Arc<dyn NostrSigner>>,
    remote: Option<RemoteSigner>,
}

impl GatewayKeySigner {
    /// Sign every message with the local key.
    pub fn new(keys: Keys) -> Self {
        Self::configured(Some(keys), None)
    }

    /// Configure either or both sources of signing authority.
    pub fn configured(keys: Option<Keys>, remote: Option<RemoteSigner>) -> Self {
        Self {
            signer: keys.map(|k| Arc::new(k) as Arc<dyn NostrSigner>),
            remote,
        }
    }

    fn local(&self) -> Result<Arc<dyn NostrSigner>, SignerError> {
        self.signer.clone().ok_or_else(|| {
            SignerError::Unconfigured("registration has no source-agent or local signer".into())
        })
    }
}

#[async_trait]
impl MessageSigner for GatewayKeySigner {
    async fn identity(&self, bound_agent: Option<PublicKey>) -> Result<Identity, SignerError> {
        match (&self.remote, bound_agent) {
            (Some(custodian), Some(agent)) => Ok(Identity::Remote {
                custodian: custodian.clone(),
                agent,
            }),
            _ => self.local().map(Identity::Local),
        }
    }
}
