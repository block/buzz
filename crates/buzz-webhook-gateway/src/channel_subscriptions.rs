//! A live, complete relay subscription snapshot for each posting identity.
use crate::config::RelayScheme;
use crate::relay_ws::RelaySession;
use crate::signer::{MessageSigner, SignerError};
use crate::subscription_artifact::{self, tag, Rule};
use buzz_ws_client::{RelayMessage, WsClientError};
use nostr::{Event, EventId, NostrSigner, PublicKey};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{watch, Mutex},
    task::JoinHandle,
    time::{timeout, Instant},
};
use uuid::Uuid;

const MEMBERSHIP: &str = "membership";
const NOTICES: &str = "membership-notices";
const CHANNEL_TYPES: [&str; 5] = ["stream", "forum", "dm", "workflow", "system"];
const MEMBERSHIP_LIMIT: usize = 1_000; // the relay's maximum ordinary REQ page
const CHANNELS_PER_SYNC: usize = 250; // NIP-AR allows 256 tag values across all predicates
const SYNC_TIMEOUT: Duration = Duration::from_secs(20);
const READY_TIMEOUT: Duration = Duration::from_secs(8);
const REFRESH_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// The relay-backed source of candidates for webhook fan-out.
pub struct ChannelSubscriptions {
    scheme: RelayScheme,
    signer: Arc<dyn MessageSigner>,
    sessions: Mutex<HashMap<(String, PublicKey), Session>>,
}

struct Session {
    rules: watch::Receiver<Option<Arc<RuleSet>>>,
    task: JoinHandle<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Default, Clone)]
pub(crate) struct RuleSet(BTreeMap<Uuid, (EventId, Option<Arc<Rule>>)>);

impl RuleSet {
    pub(crate) fn rules(&self) -> impl Iterator<Item = &Rule> {
        self.0.values().filter_map(|(_, rule)| rule.as_deref())
    }

    async fn apply(
        &mut self,
        event: Box<Event>,
        channels: &BTreeSet<Uuid>,
        agent: PublicKey,
    ) -> bool {
        let Some(artifact) = tag(&event, "d").and_then(|value| Uuid::parse_str(value).ok()) else {
            return false;
        };
        let channel = tag(&event, "h").and_then(|value| Uuid::parse_str(value).ok());
        let agent_hex = agent.to_hex();
        let Some(channel) = channel.filter(|channel| {
            event.kind.as_u16() == subscription_artifact::KIND
                && tag(&event, "op") != Some("delete")
                && tag(&event, "type") == Some(subscription_artifact::RECORD_TYPE)
                && channels.contains(channel)
                && subscription_artifact::id(*channel, agent) == artifact
                && event.tags.iter().any(|tag| {
                    matches!(
                        tag.as_slice(),
                        [name, value, ..] if name == "p" && value == &agent_hex
                    )
                })
        }) else {
            return self.0.remove(&artifact).is_some();
        };
        let event_id = event.id;
        if self.0.get(&artifact).is_some_and(|(id, _)| *id == event_id) {
            return false;
        }
        let compiled =
            tokio::task::spawn_blocking(move || Rule::compile(&event, artifact, channel))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
        let rule = match compiled {
            Ok(rule) => Some(Arc::new(rule)),
            Err(error) => {
                tracing::warn!(%artifact, %channel, %error, "webhook subscription artifact skipped");
                None
            }
        };
        self.0.insert(artifact, (event_id, rule));
        true
    }
}

pub(crate) struct Snapshot {
    pub rules: Arc<RuleSet>,
    receiver: watch::Receiver<Option<Arc<RuleSet>>>,
}

impl Snapshot {
    pub(crate) fn is_current(&self) -> bool {
        self.receiver
            .borrow()
            .as_ref()
            .is_some_and(|rules| Arc::ptr_eq(rules, &self.rules))
    }
}

impl ChannelSubscriptions {
    /// Construct a source. A relay socket is opened lazily on the first lookup.
    pub fn new(scheme: RelayScheme, signer: Arc<dyn MessageSigner>) -> Self {
        Self {
            scheme,
            signer,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn snapshot(
        &self,
        host: &str,
        integration: Uuid,
    ) -> Result<Snapshot, SignerError> {
        let signer = self
            .signer
            .signer_for_integration(host, integration)
            .await?;
        let agent = signer
            .get_public_key()
            .await
            .map_err(|error| SignerError::Unavailable(error.to_string()))?;
        let mut receiver = {
            let mut sessions = self.sessions.lock().await;
            sessions
                .entry((host.to_owned(), agent))
                .or_insert_with(|| {
                    let (sender, receiver) = watch::channel(None);
                    let url = self.scheme.origin(host, true);
                    let task = tokio::spawn(supervise(url, signer, agent, sender));
                    Session {
                        rules: receiver,
                        task,
                    }
                })
                .rules
                .clone()
        };
        let rules = timeout(READY_TIMEOUT, receiver.wait_for(Option::is_some))
            .await
            .map_err(|_| SignerError::Unavailable("channel subscription sync is not ready".into()))?
            .map_err(|_| SignerError::Unavailable("channel subscription sync stopped".into()))?
            .clone()
            .ok_or_else(|| {
                SignerError::Unavailable("channel subscription sync is not ready".into())
            })?;
        Ok(Snapshot { rules, receiver })
    }
}

async fn supervise(
    url: String,
    signer: Arc<dyn NostrSigner>,
    agent: PublicKey,
    sender: watch::Sender<Option<Arc<RuleSet>>>,
) {
    let mut cap_ms = 500;
    loop {
        let result = sync_session(&url, &signer, agent, &sender).await;
        if sender.send_replace(None).is_some() {
            cap_ms = 500;
        }
        match result {
            Ok(()) => tracing::debug!(%url, "refreshing webhook channel subscriptions"),
            Err(error) => {
                tracing::warn!(%url, %error, "webhook channel subscription sync interrupted")
            }
        }
        // Draw jitter from the same system RNG used for random UUIDs.
        let delay_ms = cap_ms / 2 + Uuid::new_v4().as_u128() as u64 % (cap_ms / 2);
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        cap_ms = (cap_ms * 2).min(30_000);
    }
}

async fn sync_session(
    url: &str,
    signer: &Arc<dyn NostrSigner>,
    agent: PublicKey,
    sender: &watch::Sender<Option<Arc<RuleSet>>>,
) -> Result<(), WsClientError> {
    let mut relay = RelaySession::connect(url, signer, None).await?;
    let (channels, mut rules) = timeout(SYNC_TIMEOUT, initial_sync(&mut relay, agent))
        .await
        .map_err(|_| WsClientError::Timeout)??;
    tracing::debug!(%url, channels = channels.len(), rules = rules.rules().count(), "webhook channel subscriptions synced");
    sender.send_replace(Some(Arc::new(rules.clone())));
    let refresh = Instant::now() + REFRESH_INTERVAL;
    loop {
        let remaining = refresh.saturating_duration_since(Instant::now());
        let message = match relay.next(remaining).await {
            Err(WsClientError::Timeout) if Instant::now() >= refresh => return Ok(()),
            message => message?,
        };
        match message {
            RelayMessage::Event {
                subscription_id, ..
            } if subscription_id == NOTICES => {
                return Ok(());
            }
            RelayMessage::Event {
                subscription_id,
                event,
            } if subscription_id.starts_with("rules-") => {
                if rules.apply(event, &channels, agent).await {
                    sender.send_replace(Some(Arc::new(rules.clone())));
                }
            }
            RelayMessage::Closed {
                subscription_id,
                message,
            } if subscription_id != MEMBERSHIP => {
                return Err(WsClientError::UnexpectedMessage(message));
            }
            _ => {}
        }
    }
}

async fn initial_sync(
    relay: &mut RelaySession,
    agent: PublicKey,
) -> Result<(BTreeSet<Uuid>, RuleSet), WsClientError> {
    let agent_hex = agent.to_hex();
    relay
        .request(
            NOTICES,
            vec![json!({
                "kinds": [44100, 44101],
                "#p": [&agent_hex],
                "#t": CHANNEL_TYPES,
                "limit": 0,
            })],
        )
        .await?;
    read_snapshot(relay, NOTICES, |_| {}).await?;

    relay
        .request(
            MEMBERSHIP,
            vec![json!({
                "kinds": [39002],
                "#p": [&agent_hex],
                "#t": CHANNEL_TYPES,
                "limit": MEMBERSHIP_LIMIT,
            })],
        )
        .await?;
    let mut channels = BTreeSet::new();
    let mut rows = 0;
    read_snapshot(relay, MEMBERSHIP, |event| {
        rows += 1;
        if let Some(channel) = tag(&event, "d").and_then(|value| Uuid::parse_str(value).ok()) {
            channels.insert(channel);
        }
    })
    .await?;
    if rows >= MEMBERSHIP_LIMIT {
        return Err(WsClientError::UnexpectedMessage(
            "channel membership query reached its limit".into(),
        ));
    }
    relay.close(MEMBERSHIP).await?;

    let mut rules = RuleSet::default();
    let channel_ids: Vec<_> = channels.iter().collect();
    // Open each chunk before continuing to consume the single event stream.
    let mut pending = BTreeSet::new();
    for (index, chunk) in channel_ids.chunks(CHANNELS_PER_SYNC).enumerate() {
        let sub = format!("rules-{index}");
        relay
            .request(
                &sub,
                vec![json!({
                    "artifact": "current",
                    "#h": chunk,
                    "#type": [subscription_artifact::RECORD_TYPE],
                    "#p": [&agent_hex],
                })],
            )
            .await?;
        pending.insert(sub);
    }
    while !pending.is_empty() {
        match relay.next(SYNC_TIMEOUT).await? {
            RelayMessage::Eose { subscription_id } => {
                pending.remove(&subscription_id);
            }
            RelayMessage::Event {
                subscription_id,
                event,
            } if subscription_id.starts_with("rules-") => {
                rules.apply(event, &channels, agent).await;
            }
            RelayMessage::Event {
                subscription_id, ..
            } if subscription_id == NOTICES => {
                return Err(WsClientError::UnexpectedMessage(
                    "membership changed during sync".into(),
                ));
            }
            RelayMessage::Closed {
                subscription_id,
                message,
            } if subscription_id != MEMBERSHIP => {
                return Err(WsClientError::UnexpectedMessage(message));
            }
            _ => {}
        }
    }
    Ok((channels, rules))
}

async fn read_snapshot(
    relay: &mut RelaySession,
    subscription: &str,
    mut on_event: impl FnMut(Box<Event>),
) -> Result<(), WsClientError> {
    loop {
        match relay.next(SYNC_TIMEOUT).await? {
            RelayMessage::Eose { subscription_id } if subscription_id == subscription => {
                return Ok(())
            }
            RelayMessage::Event {
                subscription_id, ..
            } if subscription_id == NOTICES && subscription != NOTICES => {
                return Err(WsClientError::UnexpectedMessage(
                    "membership changed during discovery".into(),
                ));
            }
            RelayMessage::Event {
                subscription_id,
                event,
            } if subscription_id == subscription => on_event(event),
            RelayMessage::Closed { message, .. } => {
                return Err(WsClientError::UnexpectedMessage(message))
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{fanout::BUDGET, filter::Delivery};
    use nostr::{EventBuilder, Keys, Kind, Tag};

    #[tokio::test]
    async fn heads_replace_cached_filters_and_invalid_heads_do_not_keep_old_rules() {
        let author = Keys::generate();
        let agent = Keys::generate().public_key();
        let one = Uuid::new_v4();
        let two = Uuid::new_v4();
        let channels = BTreeSet::from([one, two]);
        let head = |channel, op, content| {
            Box::new(
                EventBuilder::new(Kind::Custom(subscription_artifact::KIND), content)
                    .tags([
                        Tag::parse(["d", &subscription_artifact::id(channel, agent).to_string()])
                            .unwrap(),
                        Tag::parse(["h", &channel.to_string()]).unwrap(),
                        Tag::parse(["type", subscription_artifact::RECORD_TYPE]).unwrap(),
                        Tag::parse(["op", op]).unwrap(),
                        Tag::parse(["p", &agent.to_hex()]).unwrap(),
                    ])
                    .sign_with_keys(&author)
                    .unwrap(),
            )
        };
        let input = Delivery::new("github", "pull_request.opened", &json!({"number": 42}));
        let rule = |filter: &str, transform: &str| {
            json!({
                "version": 1, "filter": filter, "transform": transform
            })
            .to_string()
        };
        let mut rules = RuleSet::default();
        let created = head(one, "create", rule("payload.number == 42", "payload"));
        assert!(rules.apply(created.clone(), &channels, agent).await);
        assert!(!rules.apply(created, &channels, agent).await);
        assert!(
            rules
                .apply(
                    head(two, "create", rule("true", "payload")),
                    &channels,
                    agent
                )
                .await
        );
        let matches = |rules: &RuleSet, channel| {
            rules
                .rules()
                .find(|rule| rule.channel == channel)
                .map(|rule| rule.filter.matches(&input, &BUDGET).unwrap())
        };
        assert_eq!(matches(&rules, one), Some(true));
        assert!(
            rules
                .apply(
                    head(one, "update", rule("false", "payload")),
                    &channels,
                    agent
                )
                .await
        );
        assert_eq!(matches(&rules, one), Some(false));
        assert!(
            rules
                .apply(
                    head(one, "update", rule("true", "unknown")),
                    &channels,
                    agent
                )
                .await
        );
        assert_eq!(matches(&rules, one), None);
        assert_eq!(matches(&rules, two), Some(true));
        assert!(
            rules
                .apply(head(two, "delete", String::new()), &channels, agent)
                .await
        );
        assert_eq!(rules.rules().count(), 0);
    }
}
