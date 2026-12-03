//! Source-agent profile reads for the owner registration service.
use super::NetworkRelayClient;
use crate::config::RelayScheme;
use crate::signer::MessageSigner;
use async_trait::async_trait;
use nostr::{Event, PublicKey, Url};
use std::sync::Arc;
use tokio::sync::Semaphore;

/// Reads the current source-agent profile used for owner registration.
#[async_trait]
pub trait ProfileReader: Send + Sync {
    /// Return the latest kind-0 event visible to the configured reading identity.
    async fn current_profile(
        &self,
        community: &str,
        agent: PublicKey,
    ) -> Result<Option<Event>, String>;
}

/// Bounded ownership lookups through the shared relay transport.
pub struct RelayProfiles {
    relay: Arc<NetworkRelayClient>,
    scheme: RelayScheme,
    signer: Arc<dyn MessageSigner>,
    lookups: Semaphore,
}

impl RelayProfiles {
    /// Use the configured relay scheme and signing identity for profile queries.
    pub fn new(
        relay: Arc<NetworkRelayClient>,
        scheme: RelayScheme,
        signer: Arc<dyn MessageSigner>,
    ) -> Self {
        Self {
            relay,
            scheme,
            signer,
            lookups: Semaphore::new(32),
        }
    }
}

#[async_trait]
impl ProfileReader for RelayProfiles {
    async fn current_profile(
        &self,
        community: &str,
        agent: PublicKey,
    ) -> Result<Option<Event>, String> {
        let _permit = self.lookups.try_acquire().map_err(|e| e.to_string())?;
        let url = Url::parse(&format!("{}/query", self.scheme.origin(community, false)))
            .map_err(|e| e.to_string())?;
        let reader = self
            .signer
            .identity(Some(agent))
            .await
            .map_err(|e| e.to_string())?;
        let filter = serde_json::json!({"kinds":[0],"authors":[agent],"limit":1});
        self.relay.query_one(&url, filter, &reader).await
    }
}
