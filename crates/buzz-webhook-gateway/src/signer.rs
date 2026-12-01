//! Choose the agent responsible for a delivery. A remote custodian signs for
//! bound agents. A local key can sign both the event and its NIP-98 HTTP submission.
use async_trait::async_trait;
use nostr::{Keys, NostrSigner};
use std::sync::Arc;
use thiserror::Error;
use uuid::Uuid;

/// Where a message is going.
#[derive(Debug, Clone, Copy)]
pub struct SigningTarget<'a> {
    /// Bound agent whose key must sign. Relay-provisioned integrations may have no binding.
    pub source_agent: Option<nostr::PublicKey>,
    pub community_host: &'a str,
    pub integration_id: Uuid,
    pub subscription_id: Uuid,
    pub channel_id: Uuid,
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

/// Resolves the identity that authors a message and signs its submission.
#[async_trait]
pub trait MessageSigner: Send + Sync {
    /// Remote custody for bound source agents, when configured.
    fn remote(&self) -> Option<&crate::remote_signer::RemoteSigner> {
        None
    }

    /// Resolve the posting identity before a destination channel is known.
    /// Relay-backed subscription routing needs the same identity for all
    /// destinations of an integration.
    async fn signer_for_integration(
        &self,
        _community_host: &str,
        _integration_id: Uuid,
    ) -> Result<Arc<dyn NostrSigner>, SignerError> {
        Err(SignerError::Unconfigured(
            "relay-backed subscriptions require an integration-wide signer".into(),
        ))
    }

    /// The signer for the kind-9 event bound for `target`, also used for the
    /// NIP-98 authorization of the request that submits it.
    async fn signer_for(
        &self,
        target: &SigningTarget<'_>,
    ) -> Result<Arc<dyn NostrSigner>, SignerError>;
}

/// Selects remote custody for managed agents and the configured local key for legacy registrations.
pub struct GatewayKeySigner {
    signer: Option<Arc<dyn NostrSigner>>,
    remote: Option<crate::remote_signer::RemoteSigner>,
}

impl GatewayKeySigner {
    /// Sign every message with the local key.
    pub fn new(keys: Keys) -> Self {
        Self::configured(Some(keys), None)
    }

    /// Configure either or both sources of signing authority.
    pub fn configured(
        keys: Option<Keys>,
        remote: Option<crate::remote_signer::RemoteSigner>,
    ) -> Self {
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
    fn remote(&self) -> Option<&crate::remote_signer::RemoteSigner> {
        self.remote.as_ref()
    }

    async fn signer_for_integration(
        &self,
        _community_host: &str,
        _integration_id: Uuid,
    ) -> Result<Arc<dyn NostrSigner>, SignerError> {
        self.local()
    }

    async fn signer_for(
        &self,
        _target: &SigningTarget<'_>,
    ) -> Result<Arc<dyn NostrSigner>, SignerError> {
        self.local()
    }
}
