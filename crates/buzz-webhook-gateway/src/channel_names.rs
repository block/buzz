//! Opt-in pilot for binding a caller-supplied name to a stable channel ID.
use crate::config::RelayScheme;
use crate::relay_ws::RelaySession;
use crate::signer::{Identity, MessageSigner, SignerError};
use crate::store::ClaimedDelivery;
use buzz_ws_client::RelayMessage;
use nostr::{Event, EventId, PublicKey};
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
const PAGE_SIZE: usize = 200;
const MAX_PAGES: usize = 50;

/// An integration-scoped pilot. Cached bindings are durable in Postgres.
pub struct ChannelNames {
    pool: PgPool,
    signer: Arc<dyn MessageSigner>,
    scheme: RelayScheme,
    auth_scheme: Option<RelayScheme>,
    pub(crate) integration: Uuid,
    relay_pubkey: PublicKey,
    cache: Mutex<HashMap<Key, Uuid>>,
    flights: Vec<tokio::sync::Mutex<Option<(Key, tokio::time::Instant)>>>,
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
        // scanning the directory. Never remember transport or storage failures.
        let missing = || SignerError::Unconfigured("channel name not found".into());
        if last_miss
            .as_ref()
            .is_some_and(|(k, at)| k == &key && at.elapsed() < MISS_TTL)
        {
            return Err(missing());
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
                SignerError::Unavailable("channel listing connection unavailable".into())
            })?;
            let Some(id) = lookup(&mut relay, &key.3, self.relay_pubkey).await? else {
                *last_miss = Some((key, tokio::time::Instant::now()));
                return Err(missing());
            };
            // Other gateway instances may have resolved the same name in parallel.
            // Only the first binding wins, even if the channel was renamed meanwhile.
            let inserted = sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO webhook_gateway_channel_name_bindings
                 (community_host, integration_id, agent, channel_name, channel_id)
                 VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING RETURNING channel_id",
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
) -> Result<Option<Uuid>, SignerError> {
    for attempt in 0..2 {
        let (found, pages) = scan(relay, name, author).await?;
        if let Some((id, event_id)) = found {
            confirm(relay, name, author, id, event_id).await?;
            return Ok(Some(id));
        }
        if pages == 1 || attempt == 1 {
            break;
        }
    }
    Ok(None)
}

async fn scan(
    relay: &mut RelaySession,
    name: &str,
    author: PublicKey,
) -> Result<(Option<(Uuid, EventId)>, usize), SignerError> {
    use std::cmp::Reverse;
    let mut cursor = None;
    let mut found = None;
    for page in 0..MAX_PAGES {
        let sub = Uuid::new_v4().to_string();
        let mut filter = serde_json::json!({"kinds":[39000], "authors":[author.to_hex()], "#t":["stream", "forum"], "limit":PAGE_SIZE});
        if let Some((Reverse(time), id)) = cursor {
            filter["until"] = serde_json::json!(time);
            filter["before_id"] = serde_json::json!(id);
        }
        tracing::debug!("webhook channel directory lookup page");
        relay
            .request(&sub, vec![filter])
            .await
            .map_err(|_| SignerError::Unavailable("channel listing request failed".into()))?;
        let boundary = cursor;
        let mut count = 0;
        loop {
            match relay
                .next(Duration::from_secs(10))
                .await
                .map_err(|_| SignerError::Unavailable("channel listing unavailable".into()))?
            {
                RelayMessage::Event {
                    subscription_id,
                    event,
                } if subscription_id == sub => {
                    let key = (Reverse(event.created_at.as_secs()), event.id);
                    if boundary.is_some_and(|last| key <= last)
                        || count == PAGE_SIZE
                        || !valid_author(&event, author)
                    {
                        return Err(SignerError::Unavailable("invalid channel listing".into()));
                    }
                    count += 1;
                    cursor = cursor.max(Some(key));
                    if let Some(id) = eligible(&event, name) {
                        if found.replace((id, event.id)).is_some() {
                            return Err(SignerError::Unconfigured(
                                "channel name is ambiguous".into(),
                            ));
                        }
                    }
                }
                RelayMessage::Eose { subscription_id } if subscription_id == sub => break,
                RelayMessage::Closed {
                    subscription_id, ..
                } if subscription_id == sub => {
                    return Err(SignerError::Unavailable("channel listing closed".into()))
                }
                RelayMessage::Notice { .. } => {
                    return Err(SignerError::Unavailable("channel listing rejected".into()))
                }
                _ => {}
            }
        }
        relay
            .close(&sub)
            .await
            .map_err(|_| SignerError::Unavailable("channel listing close failed".into()))?;
        if count < PAGE_SIZE {
            return Ok((found, page + 1));
        }
    }
    Err(SignerError::Unconfigured(
        "channel listing is too large to resolve safely".into(),
    ))
}

async fn confirm(
    relay: &mut RelaySession,
    name: &str,
    author: PublicKey,
    id: Uuid,
    original: EventId,
) -> Result<(), SignerError> {
    let sub = Uuid::new_v4().to_string();
    let filter = serde_json::json!({"kinds":[39000], "authors":[author.to_hex()], "#d":[id.to_string()], "limit":2});
    tracing::debug!("webhook channel directory confirmation");
    relay
        .request(&sub, vec![filter])
        .await
        .map_err(|_| SignerError::Unavailable("channel confirmation request failed".into()))?;
    let mut confirmed = false;
    loop {
        match relay
            .next(Duration::from_secs(10))
            .await
            .map_err(|_| SignerError::Unavailable("channel confirmation unavailable".into()))?
        {
            RelayMessage::Event {
                subscription_id,
                event,
            } if subscription_id == sub => {
                if confirmed || !valid_confirmation(&event, name, author, id, original) {
                    return Err(SignerError::Unavailable(
                        "channel changed during lookup".into(),
                    ));
                }
                confirmed = true;
            }
            RelayMessage::Eose { subscription_id } if subscription_id == sub => break,
            RelayMessage::Closed {
                subscription_id, ..
            } if subscription_id == sub => {
                return Err(SignerError::Unavailable(
                    "channel confirmation closed".into(),
                ))
            }
            RelayMessage::Notice { .. } => {
                return Err(SignerError::Unavailable(
                    "channel confirmation rejected".into(),
                ))
            }
            _ => {}
        }
    }
    relay
        .close(&sub)
        .await
        .map_err(|_| SignerError::Unavailable("channel confirmation close failed".into()))?;
    if confirmed {
        Ok(())
    } else {
        Err(SignerError::Unavailable(
            "channel changed during lookup".into(),
        ))
    }
}

fn valid_author(event: &Event, author: PublicKey) -> bool {
    event.pubkey == author && event.verify().is_ok()
}

fn valid_confirmation(
    event: &Event,
    name: &str,
    author: PublicKey,
    id: Uuid,
    original: EventId,
) -> bool {
    valid_author(event, author) && event.id == original && eligible(event, name) == Some(id)
}

fn eligible(event: &Event, name: &str) -> Option<Uuid> {
    let tags = || event.tags.iter().map(|tag| tag.as_slice());
    let value = |key: &str| {
        tags()
            .find(|tag| tag.first().is_some_and(|v| v == key))
            .and_then(|tag| tag.get(1))
            .map(String::as_str)
    };
    if event.kind.as_u16() != 39000
        || value("name").is_none_or(|v| !v.eq_ignore_ascii_case(name))
        || !tags().any(|t| t.first().is_some_and(|v| v == "public"))
        || tags().any(|t| t.first().is_some_and(|v| v == "unlisted" || v == "private"))
        || value("archived") == Some("true")
        || !matches!(value("t"), Some("stream" | "forum"))
    {
        return None;
    }
    Uuid::parse_str(value("d")?).ok().filter(|id| !id.is_nil())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn metadata(name: &str, kind: &str, flags: &[&[&str]]) -> (Event, Uuid) {
        let id = Uuid::new_v4();
        let mut tags = vec![
            Tag::identifier(id.to_string()),
            Tag::parse(["name", name]).unwrap(),
            Tag::parse(["t", kind]).unwrap(),
        ];
        tags.extend(
            flags
                .iter()
                .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
        );
        (
            EventBuilder::new(Kind::Custom(39000), "")
                .tags(tags)
                .sign_with_keys(&Keys::generate())
                .unwrap(),
            id,
        )
    }

    #[test]
    fn confirmation_requires_expected_signer_and_unchanged_event() {
        let (event, id) = metadata("ops", "stream", &[&["public"]]);
        let author = event.pubkey;
        assert!(valid_confirmation(&event, "ops", author, id, event.id));
        assert!(!valid_author(&event, Keys::generate().public_key()));
        assert!(!valid_confirmation(
            &event,
            "ops",
            Keys::generate().public_key(),
            id,
            event.id
        ));
        assert!(!valid_confirmation(
            &event,
            "ops",
            author,
            Uuid::new_v4(),
            event.id
        ));
        assert!(!valid_confirmation(&event, "other", author, id, event.id));
        let (other, _) = metadata("ops", "stream", &[&["public"]]);
        assert!(!valid_confirmation(&event, "ops", author, id, other.id));
    }

    #[test]
    fn only_active_listed_public_streams_and_forums_match() {
        for kind in ["stream", "forum"] {
            let (event, id) = metadata("Operations", kind, &[&["public"]]);
            assert_eq!(eligible(&event, "operations"), Some(id));
            assert_eq!(eligible(&event, "different"), None);
        }
        for (kind, flags) in [
            ("group", vec![&["public"][..]]),
            ("stream", vec![&["private"][..]]),
            ("stream", vec![&["public"][..], &["unlisted"][..]]),
            ("stream", vec![&["public"][..], &["archived", "true"][..]]),
        ] {
            assert_eq!(eligible(&metadata("ops", kind, &flags).0, "ops"), None);
        }
    }
}
