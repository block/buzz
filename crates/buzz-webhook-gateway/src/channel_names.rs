//! Opt-in pilot for binding a caller-supplied name to a stable channel ID.
use crate::config::RelayScheme;
use crate::relay_ws::RelaySession;
use crate::signer::{Identity, MessageSigner, SignerError};
use crate::store::ClaimedDelivery;
use buzz_core::channel_lookup::{self, listed_channel_id, AMBIGUOUS, NOT_FOUND};
use buzz_ws_client::RelayMessage;
use nostr::{Event, PublicKey};
use sqlx::PgPool;
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

type Key = (String, Uuid, String, String);
const MISS_TTL: Duration = Duration::from_secs(5);

struct LookupMiss {
    key: Key,
    at: tokio::time::Instant,
    reason: String,
}

/// An integration-scoped pilot. Cached bindings are durable in Postgres.
pub struct ChannelNames {
    pool: PgPool,
    signer: Arc<dyn MessageSigner>,
    scheme: RelayScheme,
    auth_scheme: Option<RelayScheme>,
    pub(crate) integration: Uuid,
    relay_pubkey: PublicKey,
    cache: Mutex<HashMap<Key, Uuid>>,
    flights: Vec<tokio::sync::Mutex<Option<LookupMiss>>>,
}

impl ChannelNames {
    /// Bind one integration to its trusted relay metadata signer.
    pub fn new(
        pool: PgPool,
        signer: Arc<dyn MessageSigner>,
        scheme: RelayScheme,
        auth_scheme: Option<RelayScheme>,
        integration: Uuid,
        relay_pubkey: PublicKey,
    ) -> Self {
        Self {
            pool,
            signer,
            scheme,
            auth_scheme,
            integration,
            relay_pubkey,
            cache: Mutex::new(HashMap::new()),
            flights: (0..64).map(|_| tokio::sync::Mutex::new(None)).collect(),
        }
    }

    fn cached(&self, key: &Key) -> Result<Option<Uuid>, SignerError> {
        Ok(self
            .cache
            .lock()
            .map_err(|_| SignerError::Unavailable("name cache unavailable".into()))?
            .get(key)
            .copied())
    }

    // The caller bounds the entire operation, including lock and database waits.
    pub(crate) async fn resolve(
        &self,
        delivery: &ClaimedDelivery,
        name: &str,
    ) -> Result<Uuid, SignerError> {
        let name = name.strip_prefix('#').unwrap_or(name).to_ascii_lowercase();
        if name.is_empty()
            || name.chars().count() > buzz_core::channel::MAX_CHANNEL_NAME_CHARS
            || name.contains('\0')
        {
            return Err(SignerError::Unconfigured("invalid channel_name".into()));
        }
        let agent = delivery.source_agent.ok_or_else(|| {
            SignerError::Unconfigured(
                "channel-name routing requires a registered source-agent".into(),
            )
        })?;
        let key = (
            delivery.community_host.clone(),
            delivery.integration_id,
            agent.to_hex(),
            name,
        );
        if let Some(id) = self.cached(&key)? {
            return Ok(id);
        }
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hash);
        let mut last_miss = self.flights[hash.finish() as usize % self.flights.len()]
            .lock()
            .await;
        if let Some(id) = self.cached(&key)? {
            return Ok(id);
        }
        // One recent miss per lock keeps a burst of typos from serially
        // querying the relay. Never remember transport or storage failures.
        if let Some(miss) = last_miss
            .as_ref()
            .filter(|m| m.key == key && m.at.elapsed() < MISS_TTL)
        {
            return Err(SignerError::Unconfigured(miss.reason.clone()));
        }
        let unavailable = |_| SignerError::Unavailable("channel binding store unavailable".into());
        let read = || {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT channel_id FROM webhook_gateway_channel_name_bindings
                 WHERE community_host=$1 AND integration_id=$2 AND agent=$3 AND channel_name=$4",
            )
            .bind(&key.0)
            .bind(key.1)
            .bind(&key.2)
            .bind(&key.3)
        };
        let existing = read()
            .fetch_optional(&self.pool)
            .await
            .map_err(unavailable)?;
        let id = if let Some(id) = existing {
            id
        } else {
            let (identity, _) = self.signer.poster(Some(agent)).await?;
            let url = self.scheme.origin(&key.0, true);
            let auth_url = self.auth_scheme.unwrap_or(self.scheme).origin(&key.0, true);
            let mut relay = match &identity {
                Identity::Local(signer) => {
                    RelaySession::connect(&url, signer, None, &auth_url).await
                }
                Identity::Remote { custodian, agent } => custodian.session(&url, *agent).await,
            }
            .map_err(|_| {
                SignerError::Unavailable("channel lookup connection unavailable".into())
            })?;
            let result = lookup(&mut relay, &key.3, self.relay_pubkey).await;
            if let Err(SignerError::Unconfigured(reason)) = &result {
                *last_miss = Some(LookupMiss {
                    key: key.clone(),
                    at: tokio::time::Instant::now(),
                    reason: reason.clone(),
                });
            }
            let id = result?;
            // Other gateway instances may have resolved the same name in parallel.
            // Only the first binding wins, even if the channel was renamed meanwhile.
            // Order the insert with integration deletion without locking during relay I/O.
            let inserted = sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO webhook_gateway_channel_name_bindings
                 (community_host, integration_id, agent, channel_name, channel_id)
                 SELECT $1, id, $3, $4, $5 FROM webhook_gateway_integrations
                 WHERE id = $2 FOR KEY SHARE
                 ON CONFLICT DO NOTHING RETURNING channel_id",
            )
            .bind(&key.0)
            .bind(key.1)
            .bind(&key.2)
            .bind(&key.3)
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(unavailable)?;
            match inserted {
                Some(id) => id,
                None => read().fetch_one(&self.pool).await.map_err(unavailable)?,
            }
        };
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| SignerError::Unavailable("name cache unavailable".into()))?;
        if cache.len() >= 1024 {
            cache.clear();
        }
        cache.insert(key, id);
        Ok(id)
    }
}

async fn lookup(
    relay: &mut RelaySession,
    name: &str,
    author: PublicKey,
) -> Result<Uuid, SignerError> {
    let sub = Uuid::new_v4().to_string();
    let filter = channel_lookup::filter(name, author);
    relay
        .request(&sub, vec![serde_json::json!(filter)])
        .await
        .map_err(|_| SignerError::Unavailable("channel lookup request failed".into()))?;
    let mut found = None;
    loop {
        match relay
            .next(Duration::from_secs(10))
            .await
            .map_err(|_| SignerError::Unavailable("channel lookup unavailable".into()))?
        {
            RelayMessage::Event {
                subscription_id,
                event,
            } if subscription_id == sub => {
                let id = verified_channel(&event, name, author)
                    .ok_or_else(|| SignerError::Unavailable("invalid channel metadata".into()))?;
                if let Some(previous) = found.replace(id) {
                    if id != previous {
                        return Err(SignerError::Unconfigured(
                            "channel name is ambiguous".into(),
                        ));
                    }
                    return Err(SignerError::Unavailable(
                        "duplicate channel metadata".into(),
                    ));
                }
            }
            RelayMessage::Eose { subscription_id } if subscription_id == sub => {
                // A relay predating the extension can simply match no events.
                // Treating its empty EOSE as a miss would drop the delivery.
                break;
            }
            RelayMessage::Closed {
                subscription_id,
                message,
            } if subscription_id == sub => {
                if found.is_none() {
                    match message.as_str() {
                        NOT_FOUND => {
                            return Err(SignerError::Unconfigured("channel name not found".into()))
                        }
                        AMBIGUOUS => {
                            return Err(SignerError::Unconfigured(
                                "channel name is ambiguous".into(),
                            ))
                        }
                        _ => {}
                    }
                }
                return Err(SignerError::Unavailable("channel lookup closed".into()));
            }
            RelayMessage::Notice { .. } => {
                return Err(SignerError::Unavailable("channel lookup rejected".into()));
            }
            _ => {}
        }
    }
    relay
        .close(&sub)
        .await
        .map_err(|_| SignerError::Unavailable("channel lookup close failed".into()))?;
    found.ok_or_else(|| SignerError::Unavailable("empty or unsupported channel lookup".into()))
}

fn verified_channel(event: &Event, name: &str, author: PublicKey) -> Option<Uuid> {
    if event.pubkey != author || event.verify().is_err() {
        return None;
    }
    listed_channel_id(event, name)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    #[test]
    fn requires_expected_signer_and_valid_signature() {
        let id = Uuid::new_v4();
        let mut event = EventBuilder::new(Kind::Custom(39000), "")
            .tags([
                Tag::identifier(id.to_string()),
                Tag::parse(["name", "ops"]).unwrap(),
                Tag::parse(["t", "stream"]).unwrap(),
                Tag::parse(["public"]).unwrap(),
            ])
            .sign_with_keys(&Keys::generate())
            .unwrap();
        let author = event.pubkey;
        assert_eq!(verified_channel(&event, "ops", author), Some(id));
        assert_eq!(
            verified_channel(&event, "ops", Keys::generate().public_key()),
            None
        );
        event.content.push('!');
        assert_eq!(verified_channel(&event, "ops", author), None);
    }
}
