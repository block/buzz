//! Choose the agent responsible for a delivery. A local key signs both the
//! event and its relay session.
use async_trait::async_trait;
use nostr::{Keys, NostrSigner, PublicKey};
use std::sync::Arc;
use thiserror::Error;

/// Who posts for an integration.
#[derive(Clone)]
pub enum Identity {
    /// The gateway's own key signs.
    Local(Arc<dyn NostrSigner>),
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
        let Identity::Local(signer) = &identity;
        let key = signer
            .get_public_key()
            .await
            .map_err(|e| SignerError::Unavailable(e.to_string()))?;
        if bound_agent.is_some_and(|bound| bound != key) {
            return Err(SignerError::Unconfigured(
                "signer does not match the registered source-agent".into(),
            ));
        }
        Ok((identity, key))
    }
}

/// Signs every message with the gateway's own key.
pub struct GatewayKeySigner {
    signer: Arc<dyn NostrSigner>,
}

impl GatewayKeySigner {
    pub fn new(keys: Keys) -> Self {
        Self {
            signer: Arc::new(keys),
        }
    }
}

#[async_trait]
impl MessageSigner for GatewayKeySigner {
    async fn identity(&self, _bound_agent: Option<PublicKey>) -> Result<Identity, SignerError> {
        Ok(Identity::Local(self.signer.clone()))
    }
}
