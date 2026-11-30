//! A live, complete relay subscription snapshot for each posting identity.
use crate::config::RelayScheme;
use crate::filter::CompileError;
use crate::relay_ws::RelaySession;
use crate::signer::{MessageSigner, SignerError};
use crate::subscription_artifact::{self, tag, Rule, RuleError};
use buzz_ws_client::{RelayMessage, WsClientError};
use nostr::{Event, EventId, NostrSigner, PublicKey};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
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
const IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const HEALTHY_SESSION: Duration = Duration::from_secs(60);
const REFRESH_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// The relay-backed source of candidates for webhook fan-out.
pub struct ChannelSubscriptions {
    scheme: RelayScheme,
    signer: Arc<dyn MessageSigner>,
    sessions: Arc<Mutex<HashMap<(String, PublicKey), Session>>>,
}

struct Session {
    rules: watch::Receiver<Option<Arc<RuleSet>>>,
    task: JoinHandle<()>,
    activity: watch::Sender<Instant>,
    identity: Arc<()>,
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
    ) -> Result<bool, WsClientError> {
        self.apply_with(
            event,
            channels,
            agent,
            |event, artifact, channel| async move {
                tokio::task::spawn_blocking(move || Rule::compile(&event, artifact, channel))
                    .await
                    .map_err(|error| error.to_string())
            },
        )
        .await
    }

    async fn apply_with<F, Fut>(
        &mut self,
        event: Box<Event>,
        channels: &BTreeSet<Uuid>,
        agent: PublicKey,
        compile: F,
    ) -> Result<bool, WsClientError>
    where
        F: FnOnce(Box<Event>, Uuid, Uuid) -> Fut,
        Fut: Future<Output = Result<Result<Rule, RuleError>, String>>,
    {
        let Some(artifact) = tag(&event, "d").and_then(|value| Uuid::parse_str(value).ok()) else {
            return Ok(false);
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
            return Ok(self.0.remove(&artifact).is_some());
        };
        let event_id = event.id;
        if self.0.get(&artifact).is_some_and(|(id, _)| *id == event_id) {
            return Ok(false);
        }
        let compiled = compile(event, artifact, channel)
            .await
            .map_err(WsClientError::UnexpectedMessage)?;
        let rule = match compiled {
            Ok(rule) => Some(Arc::new(rule)),
            Err(RuleError::Compile(CompileError::Unavailable(error))) => {
                return Err(WsClientError::UnexpectedMessage(error));
            }
            Err(error) => {
                tracing::warn!(%artifact, %channel, %error, "webhook subscription artifact skipped");
                None
            }
        };
        self.0.insert(artifact, (event_id, rule));
        Ok(true)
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
            sessions: Arc::new(Mutex::new(HashMap::new())),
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
            let key = (host.to_owned(), agent);
            if sessions
                .get(&key)
                .is_some_and(|session| session.task.is_finished() || session.activity.is_closed())
            {
                sessions.remove(&key);
            }
            let session = sessions.entry(key.clone()).or_insert_with(|| {
                let (sender, receiver) = watch::channel(None);
                let (activity, activity_rx) = watch::channel(Instant::now());
                let url = self.scheme.origin(host, true);
                let identity = Arc::new(());
                let task_identity = identity.clone();
                let sessions = self.sessions.clone();
                let task = tokio::spawn(async move {
                    run_until_idle(url, signer, agent, sender, activity_rx).await;
                    let mut sessions = sessions.lock().await;
                    if sessions
                        .get(&key)
                        .is_some_and(|session| Arc::ptr_eq(&session.identity, &task_identity))
                    {
                        sessions.remove(&key);
                    }
                });
                Session {
                    rules: receiver,
                    task,
                    activity,
                    identity,
                }
            });
            session.activity.send_replace(Instant::now());
            session.rules.clone()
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

async fn run_until_idle(
    url: String,
    signer: Arc<dyn NostrSigner>,
    agent: PublicKey,
    sender: watch::Sender<Option<Arc<RuleSet>>>,
    mut activity: watch::Receiver<Instant>,
) {
    tokio::select! {
        () = supervise(url, signer, agent, sender.clone()) => {},
        () = async {
            loop {
                let deadline = *activity.borrow_and_update() + IDLE_TIMEOUT;
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => {
                        if Instant::now() >= *activity.borrow() + IDLE_TIMEOUT { break; }
                    }
                    result = activity.changed() => if result.is_err() { break; },
                }
            }
        } => {},
    }
    sender.send_replace(None);
}

async fn supervise(
    url: String,
    signer: Arc<dyn NostrSigner>,
    agent: PublicKey,
    sender: watch::Sender<Option<Arc<RuleSet>>>,
) {
    let mut cap_ms = 500;
    tokio::time::sleep(jitter(cap_ms)).await;
    loop {
        let mut healthy_since = None;
        let result = sync_session(&url, &signer, agent, &sender, &mut healthy_since).await;
        sender.send_replace(None);
        cap_ms = next_cap(
            cap_ms,
            healthy_since.is_some_and(|started: Instant| started.elapsed() >= HEALTHY_SESSION),
        );
        match result {
            Ok(()) => tracing::debug!(%url, "refreshing webhook channel subscriptions"),
            Err(error) => {
                tracing::warn!(%url, %error, "webhook channel subscription sync interrupted")
            }
        }
        // Draw jitter from the same system RNG used for random UUIDs.
        tokio::time::sleep(jitter(cap_ms)).await;
    }
}

fn next_cap(cap_ms: u64, healthy: bool) -> u64 {
    if healthy {
        500
    } else {
        (cap_ms * 2).min(30_000)
    }
}

fn jitter(cap_ms: u64) -> Duration {
    Duration::from_millis(cap_ms / 2 + Uuid::new_v4().as_u128() as u64 % (cap_ms / 2))
}

async fn sync_session(
    url: &str,
    signer: &Arc<dyn NostrSigner>,
    agent: PublicKey,
    sender: &watch::Sender<Option<Arc<RuleSet>>>,
    healthy_since: &mut Option<Instant>,
) -> Result<(), WsClientError> {
    let mut relay = RelaySession::connect(url, signer, None).await?;
    let (channels, mut rules) = timeout(SYNC_TIMEOUT, initial_sync(&mut relay, agent))
        .await
        .map_err(|_| WsClientError::Timeout)??;
    tracing::debug!(%url, channels = channels.len(), rules = rules.rules().count(), "webhook channel subscriptions synced");
    sender.send_replace(Some(Arc::new(rules.clone())));
    *healthy_since = Some(Instant::now());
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
                apply_live(
                    &mut rules,
                    event,
                    &channels,
                    agent,
                    sender,
                    |event, artifact, channel| async move {
                        tokio::task::spawn_blocking(move || {
                            Rule::compile(&event, artifact, channel)
                        })
                        .await
                        .map_err(|error| error.to_string())
                    },
                )
                .await?;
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

async fn apply_live<F, Fut>(
    rules: &mut RuleSet,
    event: Box<Event>,
    channels: &BTreeSet<Uuid>,
    agent: PublicKey,
    sender: &watch::Sender<Option<Arc<RuleSet>>>,
    compile: F,
) -> Result<(), WsClientError>
where
    F: FnOnce(Box<Event>, Uuid, Uuid) -> Fut,
    Fut: Future<Output = Result<Result<Rule, RuleError>, String>>,
{
    sender.send_replace(None);
    rules.apply_with(event, channels, agent, compile).await?;
    sender.send_replace(Some(Arc::new(rules.clone())));
    Ok(())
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
    check_membership_limit(rows)?;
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
                rules.apply(event, &channels, agent).await?;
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

fn check_membership_limit(rows: usize) -> Result<(), WsClientError> {
    if rows >= MEMBERSHIP_LIMIT {
        tracing::error!(
            limit = MEMBERSHIP_LIMIT,
            "webhook channel membership sync reached its limit"
        );
        return Err(WsClientError::UnexpectedMessage(format!(
            "channel membership query reached the {MEMBERSHIP_LIMIT} membership limit"
        )));
    }
    Ok(())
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
        assert!(rules
            .apply(created.clone(), &channels, agent)
            .await
            .unwrap());
        assert!(!rules.apply(created, &channels, agent).await.unwrap());
        assert!(rules
            .apply(
                head(two, "create", rule("true", "payload")),
                &channels,
                agent
            )
            .await
            .unwrap());
        let matches = |rules: &RuleSet, channel| {
            rules
                .rules()
                .find(|rule| rule.channel == channel)
                .map(|rule| rule.filter.matches(&input, &BUDGET).unwrap())
        };
        assert_eq!(matches(&rules, one), Some(true));
        assert!(rules
            .apply(
                head(one, "update", rule("false", "payload")),
                &channels,
                agent
            )
            .await
            .unwrap());
        assert_eq!(matches(&rules, one), Some(false));
        assert!(rules
            .apply(
                head(one, "update", rule("true", "unknown")),
                &channels,
                agent
            )
            .await
            .unwrap());
        assert_eq!(matches(&rules, one), None);
        assert_eq!(matches(&rules, two), Some(true));
        assert!(rules
            .apply(head(two, "delete", String::new()), &channels, agent)
            .await
            .unwrap());
        assert_eq!(rules.rules().count(), 0);
    }

    fn test_head(channel: Uuid, agent: PublicKey, filter: &str) -> Box<Event> {
        Box::new(
            EventBuilder::new(
                Kind::Custom(subscription_artifact::KIND),
                json!({"version": 1, "filter": filter}).to_string(),
            )
            .tags([
                Tag::parse(["d", &subscription_artifact::id(channel, agent).to_string()]).unwrap(),
                Tag::parse(["h", &channel.to_string()]).unwrap(),
                Tag::parse(["type", subscription_artifact::RECORD_TYPE]).unwrap(),
                Tag::parse(["p", &agent.to_hex()]).unwrap(),
            ])
            .sign_with_keys(&Keys::generate())
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn transient_compilation_failure_does_not_cache_the_head() {
        let agent = Keys::generate().public_key();
        let channel = Uuid::new_v4();
        let channels = BTreeSet::from([channel]);
        let event = test_head(channel, agent, "true");
        let mut rules = RuleSet::default();
        for join_failure in [false, true] {
            let result = rules
                .apply_with(event.clone(), &channels, agent, |_, _, _| async move {
                    if join_failure {
                        Err("join failed".into())
                    } else {
                        Ok(Err(RuleError::Compile(CompileError::Unavailable(
                            "parser unavailable".into(),
                        ))))
                    }
                })
                .await;
            assert!(result.is_err());
            assert!(rules.0.is_empty());
        }
        let (sender, receiver) = watch::channel(Some(Arc::new(rules.clone())));
        let result = apply_live(
            &mut rules,
            event.clone(),
            &channels,
            agent,
            &sender,
            |_, _, _| async {
                Ok(Err(RuleError::Compile(CompileError::Unavailable(
                    "parser unavailable".into(),
                ))))
            },
        )
        .await;
        assert!(result.is_err());
        assert!(receiver.borrow().is_none());
        assert!(rules.apply(event, &channels, agent).await.unwrap());
        assert_eq!(rules.rules().count(), 1);
    }

    #[tokio::test]
    async fn live_change_invalidates_snapshot_before_compilation() {
        let agent = Keys::generate().public_key();
        let channel = Uuid::new_v4();
        let channels = BTreeSet::from([channel]);
        let mut rules = RuleSet::default();
        rules
            .apply(test_head(channel, agent, "true"), &channels, agent)
            .await
            .unwrap();
        let old = Arc::new(rules.clone());
        let (sender, receiver) = watch::channel(Some(old.clone()));
        let snapshot = Snapshot {
            rules: old,
            receiver,
        };
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            apply_live(
                &mut rules,
                test_head(channel, agent, "false"),
                &channels,
                agent,
                &sender,
                |event, artifact, channel| async move {
                    started_tx.send(()).unwrap();
                    resume_rx.await.unwrap();
                    Ok(Rule::compile(&event, artifact, channel))
                },
            )
            .await
            .unwrap();
            sender.borrow().clone().unwrap()
        });
        started_rx.await.unwrap();
        assert!(!snapshot.is_current());
        assert!(snapshot.receiver.borrow().is_none());
        resume_tx.send(()).unwrap();
        let updated = task.await.unwrap();
        let input = Delivery::new("example", "event", &json!({}));
        assert!(!updated
            .rules()
            .next()
            .unwrap()
            .filter
            .matches(&input, &BUDGET)
            .unwrap());
    }

    #[tokio::test]
    async fn idle_sessions_close_and_flapping_sessions_back_off() {
        let keys = Keys::generate();
        let agent = keys.public_key();
        let signer: Arc<dyn NostrSigner> = Arc::new(keys);
        let (sender, receiver) = watch::channel(Some(Arc::new(RuleSet::default())));
        let (_activity, activity_rx) = watch::channel(Instant::now() - IDLE_TIMEOUT);
        timeout(
            Duration::from_secs(1),
            run_until_idle(
                "ws://127.0.0.1:1".into(),
                signer,
                agent,
                sender,
                activity_rx,
            ),
        )
        .await
        .unwrap();
        assert!(receiver.borrow().is_none());
        assert_eq!(next_cap(500, false), 1000);
        assert_eq!(next_cap(1000, false), 2000);
        assert_eq!(next_cap(30_000, false), 30_000);
        assert_eq!(next_cap(8000, true), 500);
        assert!(check_membership_limit(999).is_ok());
        assert!(check_membership_limit(1000)
            .unwrap_err()
            .to_string()
            .contains("1000"));
        for _ in 0..10 {
            assert!((250..500).contains(&jitter(500).as_millis()));
        }
    }
}
