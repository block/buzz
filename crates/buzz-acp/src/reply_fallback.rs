//! Fixed fallback reply for a turn that left a person's request unanswered.
//!
//! An agent can publish to Buzz only through a tool. When a turn ends normally
//! (`end_turn`) without starting a single tool call, it published nothing.
//! For each request in that turn from a person the agent answers to, the
//! harness posts one fixed sentence, [`FALLBACK_TEXT`], in the request's
//! thread and mentions its author.
//!
//! A request is a message (kinds 9 and 40002) from the agent's owner or an
//! allowlisted person, in a DM or explicitly mentioning the agent in a channel.
//! The author must also be a human member by the same test the team loop uses
//! for resets (member role, no NIP-OA profile tag); when that cannot be read,
//! no fallback is sent. A deliberate skip is a reaction: it is a tool call, so
//! the turn is not silent.
//!
//! The fallback never repeats or summarises the model's own unsent text: that
//! text was not written for publication and can carry private context. Turns
//! that started any tool call, were cancelled, or failed keep their existing
//! handling: a tool call may already have done or published work.
//!
//! Each fallback carries `["reply-fallback", <request id>]`. Before posting,
//! the harness claims the request durably in the agent's home (see
//! [`FallbackClaims`]): a request is answered by at most one fallback, across
//! tasks and restarts, and a crash after the claim loses that fallback rather
//! than sending two. A publish whose acknowledgement is lost is looked up by
//! event id before the same signed event is sent again.
//!
//! A request carried out of a steered, interrupted or failed prompt that had
//! already invoked a tool is marked as answered on its queued event (see
//! [`exempt_requests`]), so a silent merged turn does not answer it again.
//!
//! Known residual: the harness cannot see an ordinary reply to a request. A
//! request answered, then redelivered after a crash and left silent, also gets
//! the sentence, in the same thread and to the same person.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use nostr::{Alphabet, Event, EventId, Filter, Kind, SingleLetterTag, Timestamp};
use uuid::Uuid;

use crate::queue::{BatchEvent, FlushBatch};
use crate::relay::RestClient;

/// The only text a fallback ever carries.
pub(crate) const FALLBACK_TEXT: &str =
    "I didn't produce a reply to your request. Could you try again?";

/// Tag naming the request a fallback answers: `["reply-fallback", <event id>]`.
pub(crate) const FALLBACK_TAG: &str = "reply-fallback";

/// Publish attempts per fallback, including the first.
const PUBLISH_ATTEMPTS: u32 = 3;
/// Bound on each relay call made while posting a fallback.
const RELAY_CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Pause before a reconciliation and resend; doubled for each later attempt.
const RETRY_BASE_DELAY: Duration = Duration::from_millis(500);
/// Agent-authored messages read when checking for an earlier fallback.
const LOOKUP_LIMIT: usize = 500;
/// How long a [`FallbackClaims`] claim is kept.
const CLAIM_RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);

/// Message kinds a person writes to talk to an agent.
const MESSAGE_KINDS: [u16; 2] = [
    buzz_core::kind::KIND_STREAM_MESSAGE as u16,
    buzz_core::kind::KIND_STREAM_MESSAGE_V2 as u16,
];

/// What happened to one fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FallbackOutcome {
    /// Posted now, or found on the relay after an unknown publish result.
    Posted(String),
    /// This agent already claimed this request's fallback, in this process
    /// or an earlier one.
    Claimed,
    /// An earlier fallback for this request is already on the relay.
    AlreadyPosted,
    /// The author is not a human member, or that could not be confirmed.
    NotEligible,
    /// Could not confirm the relay state or publish; nothing more is tried.
    Failed(String),
}

/// Who the agent answers to, for fallbacks. Built once from configuration.
#[derive(Debug, Clone, Default)]
pub(crate) struct FallbackPolicy {
    /// The agent's owner (hex), if known.
    pub(crate) owner: Option<String>,
    /// The explicit `respond_to` allowlist (hex), in allowlist mode only.
    pub(crate) allowlist: HashSet<String>,
    /// Configured teammate agents, never eligible.
    pub(crate) team: HashSet<String>,
}

impl FallbackPolicy {
    /// The policy for a `respond_to` mode. `nobody` answers no one, so it
    /// owes no fallbacks.
    pub(crate) fn new(
        respond_to: crate::config::RespondTo,
        owner: Option<String>,
        allowlist: &HashSet<String>,
        team: &HashSet<String>,
    ) -> Option<Self> {
        use crate::config::RespondTo;
        if matches!(respond_to, RespondTo::Nobody) {
            return None;
        }
        Some(Self {
            owner,
            allowlist: if matches!(respond_to, RespondTo::Allowlist) {
                allowlist.clone()
            } else {
                HashSet::new()
            },
            team: team.clone(),
        })
    }

    /// Whether `author` is named by the policy: the owner or the allowlist,
    /// and not a teammate agent or the agent itself.
    fn names(&self, author: &str, agent_pubkey_hex: &str) -> bool {
        author != agent_pubkey_hex
            && !self.team.contains(author)
            && (self.owner.as_deref() == Some(author) || self.allowlist.contains(author))
    }
}

/// Durable claims: one file per request whose fallback this agent has taken
/// on, written and fsynced before the fallback is published. A claim that
/// exists means "never again", across tasks and restarts. A crash between
/// claim and publish loses that one fallback; it never sends two.
#[derive(Debug, Clone)]
pub(crate) struct FallbackClaims {
    dir: PathBuf,
}

impl FallbackClaims {
    /// Claims kept under `dir`, normally in the agent's home.
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    #[cfg(test)]
    pub(crate) fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Claims in `$HOME/.buzz-acp/reply-fallback-claims`; `None` without a
    /// home, which turns fallbacks off.
    pub(crate) fn in_home() -> Option<Self> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
        Some(Self::new(
            PathBuf::from(home)
                .join(".buzz-acp")
                .join("reply-fallback-claims"),
        ))
    }

    /// Claim `request_id` durably. `Ok(false)` when it was already claimed.
    fn claim(&self, request_id: &str) -> std::io::Result<bool> {
        if request_id.len() != 64 || !request_id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(std::io::Error::other("request id is not an event id"));
        }
        std::fs::create_dir_all(&self.dir)?;
        self.prune();
        let path = self.dir.join(request_id);
        let file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(e),
        };
        file.sync_all()?;
        std::fs::File::open(&self.dir)?.sync_all()?;
        Ok(true)
    }

    /// Forget claims older than [`CLAIM_RETENTION`]. Redelivery happens
    /// within the replay window, far inside it.
    fn prune(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > CLAIM_RETENTION);
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Mark every request in `batch` as answered before it is carried into
/// another turn, so no later turn posts a fallback for it. The mark rides on
/// each event ([`BatchEvent::fallback_exempt`]) through requeue and merge and
/// cannot fail; a durable claim is also written, best effort, so a crash and
/// redelivery of the same request stays quiet too.
pub(crate) fn exempt_requests(claims: Option<&FallbackClaims>, batch: &mut FlushBatch) {
    for be in batch
        .cancelled_events
        .iter_mut()
        .chain(batch.events.iter_mut())
    {
        be.fallback_exempt = true;
        let Some(claims) = claims else { continue };
        let id = be.routing_event_id();
        if let Err(e) = claims.claim(&id) {
            tracing::warn!(
                target: "pool::reply_fallback",
                request = %id,
                "could not write the claim for a carried request (it stays exempt in the queue): {e}"
            );
        }
    }
}

/// Whether a turn that ended this way owes anyone a fallback at all.
///
/// Only a natural `end_turn` with zero tool calls qualifies. A turn that
/// started a tool call may have published or done work, so it is never
/// answered automatically.
pub(crate) fn turn_is_silent(stop_reason: &crate::acp::StopReason, tool_calls: u32) -> bool {
    matches!(stop_reason, crate::acp::StopReason::EndTurn) && tool_calls == 0
}

/// Requests in `batch` that a silent turn may owe a fallback, one per event.
///
/// A message (kinds 9 and 40002) by a person the policy names, in a DM, or
/// explicitly mentioning this agent with a `p` tag in a channel. Messages
/// carried over from a steered or interrupted turn count: the merged turn was
/// asked to handle them. The author's humanity is checked at delivery.
pub(crate) fn owed_replies(
    batch: &FlushBatch,
    policy: &FallbackPolicy,
    agent_pubkey_hex: &str,
    is_dm: bool,
) -> Vec<BatchEvent> {
    let all = || batch.cancelled_events.iter().chain(batch.events.iter());
    // A request answered by an earlier prompt stays answered, whichever copy
    // of it (or edit routed to it) this batch also holds.
    let exempt: HashSet<String> = all()
        .filter(|be| be.fallback_exempt)
        .map(BatchEvent::routing_event_id)
        .collect();
    let mut seen = HashSet::new();
    all()
        .filter(|be| !exempt.contains(&be.routing_event_id()))
        .filter(|be| is_request(&be.event, policy, agent_pubkey_hex, is_dm))
        .filter(|be| seen.insert(be.routing_event_id()))
        .cloned()
        .collect()
}

fn is_request(event: &Event, policy: &FallbackPolicy, agent_pubkey_hex: &str, is_dm: bool) -> bool {
    let tag_named = |name: &str| {
        event
            .tags
            .iter()
            .any(|tag| tag.as_slice().first().map(String::as_str) == Some(name))
    };
    MESSAGE_KINDS.contains(&event.kind.as_u16())
        && policy.names(&event.pubkey.to_hex(), agent_pubkey_hex)
        // NIP-OA: an event attested by an owner was written by an agent.
        && !tag_named("auth")
        && (is_dm
            || event.tags.iter().any(|tag| {
                let s = tag.as_slice();
                s.first().map(String::as_str) == Some("p")
                    && s.get(1).map(String::as_str) == Some(agent_pubkey_hex)
            }))
}

/// Build the signed fallback for `trigger`.
///
/// It replies in the trigger's thread, as the agent's own replies do: a
/// threaded trigger's root, or the trigger itself when it is top level. A
/// top-level DM is answered at the top level. It mentions the trigger's
/// author and names the trigger in a [`FALLBACK_TAG`] tag. It is stamped now,
/// when the fallback becomes due.
pub(crate) fn build_fallback_event(
    keys: &nostr::Keys,
    channel_id: Uuid,
    trigger: &BatchEvent,
    is_dm: bool,
) -> Result<Event, String> {
    let thread_tags = trigger.routing_thread_tags();
    let root = match (thread_tags.root_event_id, is_dm) {
        (Some(root), _) => Some(root),
        (None, false) => Some(trigger.routing_event_id()),
        (None, true) => None,
    };
    let thread_ref = root
        .map(|root| {
            EventId::from_hex(&root)
                .map(|id| buzz_sdk::ThreadRef {
                    root_event_id: id,
                    parent_event_id: id,
                })
                .map_err(|e| format!("invalid thread root {root}: {e}"))
        })
        .transpose()?;
    let author = trigger.event.pubkey.to_hex();
    let trigger_id = trigger.routing_event_id();
    let marker = nostr::Tag::parse([FALLBACK_TAG, trigger_id.as_str()])
        .map_err(|e| format!("fallback tag: {e}"))?;
    buzz_sdk::build_message(
        channel_id,
        FALLBACK_TEXT,
        thread_ref.as_ref(),
        &[author.as_str()],
        false,
        &[],
        &[],
    )
    .map_err(|e| format!("build: {e}"))?
    .tag(marker)
    .sign_with_keys(keys)
    .map_err(|e| format!("sign: {e}"))
}

/// Post the fallback for `trigger` unless it is not owed or already posted.
///
/// Fails closed: when the relay cannot be read, nothing is posted. When a
/// publish result is lost, the same signed event is looked up by id and sent
/// again only if the relay does not have it, at most [`PUBLISH_ATTEMPTS`]
/// times in all.
pub(crate) async fn deliver_fallback(
    rest: &RestClient,
    claims: &FallbackClaims,
    policy: &FallbackPolicy,
    channel_id: Uuid,
    trigger: &BatchEvent,
    is_dm: bool,
) -> FallbackOutcome {
    let trigger_id = trigger.routing_event_id();
    let author = trigger.event.pubkey.to_hex();
    if !is_human_member(rest, policy, channel_id, &author).await {
        return FallbackOutcome::NotEligible;
    }
    // A fallback posted before claims existed, or by a lost claim directory.
    match earlier_fallback_exists(rest, channel_id, &trigger_id, trigger.event.created_at).await {
        Ok(true) => return FallbackOutcome::AlreadyPosted,
        Ok(false) => {}
        Err(e) => return FallbackOutcome::Failed(format!("lookup: {e}")),
    }
    match claims.claim(&trigger_id) {
        Ok(true) => {}
        Ok(false) => return FallbackOutcome::Claimed,
        Err(e) => return FallbackOutcome::Failed(format!("claim: {e}")),
    }
    let event = match build_fallback_event(&rest.keys, channel_id, trigger, is_dm) {
        Ok(event) => event,
        Err(e) => return FallbackOutcome::Failed(e),
    };
    let id = event.id.to_hex();
    let mut last_error = String::new();
    for attempt in 0..PUBLISH_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(RETRY_BASE_DELAY * 2u32.pow(attempt - 1)).await;
            match event_exists(rest, &event.id).await {
                Ok(true) => return FallbackOutcome::Posted(id),
                Ok(false) => {}
                // Unknown again: sending the same id twice cannot duplicate
                // the message, so keep going.
                Err(e) => tracing::debug!(
                    target: "pool::reply_fallback",
                    fallback = %id,
                    "reconcile before resend failed: {e}"
                ),
            }
        }
        match tokio::time::timeout(RELAY_CALL_TIMEOUT, rest.submit_event(&event)).await {
            Ok(Ok(_)) => return FallbackOutcome::Posted(id),
            Ok(Err(e)) => last_error = format!("publish: {e}"),
            Err(_) => last_error = "publish timed out".into(),
        }
    }
    match event_exists(rest, &event.id).await {
        Ok(true) => FallbackOutcome::Posted(id),
        _ => FallbackOutcome::Failed(last_error),
    }
}

/// Whether `author` is a human member of the channel: the owner, or an
/// allowlisted member without a `bot` role or NIP-OA profile tag. The same
/// test the team loop uses for human resets. Unreadable state answers false.
async fn is_human_member(
    rest: &RestClient,
    policy: &FallbackPolicy,
    channel_id: Uuid,
    author: &str,
) -> bool {
    let members = [serde_json::json!({
        "kinds": [39002], "#d": [channel_id.to_string()], "limit": 1,
        "consistency": "strong"
    })];
    let profile = [serde_json::json!({ "kinds": [0], "authors": [author], "limit": 1 })];
    let (members, profile) = tokio::join!(
        tokio::time::timeout(RELAY_CALL_TIMEOUT, rest.query_raw(&members)),
        tokio::time::timeout(RELAY_CALL_TIMEOUT, rest.query_raw(&profile)),
    );
    let (Ok(Ok(members)), Ok(Ok(profile))) = (members, profile) else {
        return false;
    };
    crate::human_member_and_profile(author, policy.owner.as_deref(), &members, &profile)
        && !profile_declares_bot(&profile)
}

/// NIP-24: a profile whose content sets `"bot": true` is an automated account.
fn profile_declares_bot(profile: &serde_json::Value) -> bool {
    profile
        .as_array()
        .and_then(|events| events.first())
        .and_then(|event| event.get("content"))
        .and_then(serde_json::Value::as_str)
        .and_then(|content| serde_json::from_str::<serde_json::Value>(content).ok())
        .and_then(|content| content.get("bot").and_then(serde_json::Value::as_bool))
        .unwrap_or(false)
}

/// Post every fallback a silent turn owes. Logs each outcome.
pub(crate) async fn deliver_fallbacks(
    rest: &RestClient,
    claims: &FallbackClaims,
    policy: &FallbackPolicy,
    channel_id: Uuid,
    triggers: Vec<BatchEvent>,
    is_dm: bool,
) -> Vec<FallbackOutcome> {
    let mut outcomes = Vec::with_capacity(triggers.len());
    for trigger in &triggers {
        let outcome = deliver_fallback(rest, claims, policy, channel_id, trigger, is_dm).await;
        let trigger_id = trigger.routing_event_id();
        match &outcome {
            FallbackOutcome::Posted(id) => tracing::warn!(
                target: "pool::reply_fallback",
                channel = %channel_id,
                trigger = %trigger_id,
                fallback = %id,
                "turn ended without a reply; posted the fixed fallback"
            ),
            FallbackOutcome::Failed(e) => tracing::error!(
                target: "pool::reply_fallback",
                channel = %channel_id,
                trigger = %trigger_id,
                "turn ended without a reply and the fallback could not be posted: {e}"
            ),
            other => tracing::info!(
                target: "pool::reply_fallback",
                channel = %channel_id,
                trigger = %trigger_id,
                "turn ended without a reply; no fallback: {other:?}"
            ),
        }
        outcomes.push(outcome);
    }
    outcomes
}

async fn earlier_fallback_exists(
    rest: &RestClient,
    channel_id: Uuid,
    trigger_id: &str,
    since: Timestamp,
) -> Result<bool, String> {
    let filter = Filter::new()
        .kinds(MESSAGE_KINDS.map(Kind::from))
        .author(rest.keys.public_key())
        .custom_tags(
            SingleLetterTag::lowercase(Alphabet::H),
            [channel_id.to_string()],
        )
        .since(since)
        .limit(LOOKUP_LIMIT);
    let events = query(rest, filter).await?;
    if events.len() >= LOOKUP_LIMIT {
        return Err(format!(
            "more than {LOOKUP_LIMIT} agent messages since the request"
        ));
    }
    Ok(events.iter().any(|ev| is_fallback_for(ev, trigger_id)))
}

async fn event_exists(rest: &RestClient, id: &EventId) -> Result<bool, String> {
    let filter = Filter::new().id(*id).limit(1);
    let events = query(rest, filter).await?;
    let hex = id.to_hex();
    Ok(events
        .iter()
        .any(|ev| ev.get("id").and_then(serde_json::Value::as_str) == Some(hex.as_str())))
}

async fn query(rest: &RestClient, filter: Filter) -> Result<Vec<serde_json::Value>, String> {
    match tokio::time::timeout(RELAY_CALL_TIMEOUT, rest.query(&[filter])).await {
        Ok(Ok(serde_json::Value::Array(events))) => Ok(events),
        Ok(Ok(_)) => Err("query response is not an array".into()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("query timed out".into()),
    }
}

fn is_fallback_for(event: &serde_json::Value, trigger_id: &str) -> bool {
    event
        .get("tags")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|tags| {
            tags.iter().any(|tag| {
                let field = |i: usize| tag.get(i).and_then(serde_json::Value::as_str);
                field(0) == Some(FALLBACK_TAG) && field(1) == Some(trigger_id)
            })
        })
}

#[cfg(test)]
pub(crate) mod fake_relay {
    use std::sync::{Arc, Mutex};

    use axum::{extract::State, http::StatusCode, routing::post, Json, Router};
    use serde_json::Value;

    #[derive(Default)]
    pub(crate) struct Inner {
        pub(crate) events: Vec<Value>,
        pub(crate) publishes: usize,
        /// Store the next N published events but answer with an error, as
        /// when the relay accepted an event and its acknowledgement was lost.
        pub(crate) lose_acks: usize,
        /// Answer every query with an error.
        pub(crate) fail_queries: bool,
        /// Answer queries for any of these kinds with an error.
        pub(crate) fail_kinds: Vec<u64>,
        /// Hold each publish until this is notified (one permit per publish).
        pub(crate) hold_publish: Option<Arc<tokio::sync::Semaphore>>,
    }

    #[derive(Clone, Default)]
    pub(crate) struct FakeRelay(pub(crate) Arc<Mutex<Inner>>);

    impl FakeRelay {
        pub(crate) async fn start() -> (Self, String) {
            let relay = Self::default();
            let app = Router::new()
                .route("/events", post(publish))
                .route("/query", post(query))
                .with_state(relay.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (relay, url)
        }

        pub(crate) fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
            f(&mut self.0.lock().unwrap())
        }

        pub(crate) fn events(&self) -> Vec<Value> {
            self.with(|r| r.events.clone())
        }

        /// Messages the agent published (kind 9), as opposed to reactions.
        pub(crate) fn messages(&self) -> Vec<Value> {
            self.events()
                .into_iter()
                .filter(|e| e["kind"] == 9)
                .collect()
        }

        /// Seed channel membership: `(pubkey, role)` pairs.
        pub(crate) fn seed_members(&self, channel_id: uuid::Uuid, members: &[(&str, &str)]) {
            let mut tags = vec![serde_json::json!(["d", channel_id.to_string()])];
            tags.extend(
                members
                    .iter()
                    .map(|(p, role)| serde_json::json!(["p", p, "", role])),
            );
            self.with(|r| {
                r.events.push(serde_json::json!({
                    "id": format!("{:0>64}", r.events.len()), "kind": 39002, "pubkey": "00",
                    "created_at": 1, "tags": tags, "content": ""
                }))
            });
        }

        /// Seed a kind:0 profile.
        pub(crate) fn seed_profile(&self, pubkey: &str, tags: Value, content: &str) {
            self.with(|r| {
                r.events.push(serde_json::json!({
                    "id": format!("{:0>64}", r.events.len()), "kind": 0, "pubkey": pubkey,
                    "created_at": 1, "tags": tags, "content": content
                }))
            });
        }
    }

    async fn publish(
        State(relay): State<FakeRelay>,
        Json(event): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        if let Some(gate) = relay.with(|r| r.hold_publish.clone()) {
            gate.acquire().await.unwrap().forget();
        }
        relay.with(|r| {
            r.publishes += 1;
            if !r.events.iter().any(|e| e["id"] == event["id"]) {
                r.events.push(event.clone());
            }
            if r.lose_acks > 0 {
                r.lose_acks -= 1;
                return (StatusCode::BAD_REQUEST, Json(Value::Null));
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({"event_id": event["id"], "accepted": true})),
            )
        })
    }

    fn matches(filter: &Value, event: &Value) -> bool {
        let any_of = |key: &str, value: &Value| {
            filter
                .get(key)
                .and_then(Value::as_array)
                .is_none_or(|allowed| allowed.contains(value))
        };
        let h = event["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| t[0] == "h")
            .map(|t| t[1].clone())
            .collect::<Vec<_>>();
        any_of("ids", &event["id"])
            && any_of("authors", &event["pubkey"])
            && any_of("kinds", &event["kind"])
            && filter
                .get("since")
                .and_then(Value::as_u64)
                .is_none_or(|since| event["created_at"].as_u64() >= Some(since))
            && filter
                .get("#d")
                .and_then(Value::as_array)
                .is_none_or(|allowed| {
                    event["tags"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|t| t[0] == "d" && allowed.contains(&t[1]))
                })
            && filter
                .get("#h")
                .and_then(Value::as_array)
                .is_none_or(|allowed| h.iter().any(|v| allowed.contains(v)))
    }

    async fn query(
        State(relay): State<FakeRelay>,
        Json(filters): Json<Vec<Value>>,
    ) -> (StatusCode, Json<Value>) {
        relay.with(|r| {
            let failing_kind = filters.iter().any(|f| {
                f["kinds"].as_array().is_some_and(|k| {
                    k.iter()
                        .any(|k| r.fail_kinds.contains(&k.as_u64().unwrap_or(0)))
                })
            });
            if r.fail_queries || failing_kind {
                return (StatusCode::BAD_REQUEST, Json(Value::Null));
            }
            let hits: Vec<Value> = r
                .events
                .iter()
                .filter(|e| filters.iter().any(|f| matches(f, e)))
                .cloned()
                .collect();
            (StatusCode::OK, Json(Value::Array(hits)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::fake_relay::FakeRelay;
    use super::*;
    use crate::acp::StopReason;
    use crate::config::RespondTo;
    use crate::scope::SessionScope;
    use nostr::{EventBuilder, Keys, Tag};
    use serde_json::{json, Value};

    struct World {
        relay: FakeRelay,
        rest: RestClient,
        agent_hex: String,
        channel: Uuid,
        owner: Keys,
        friend: Keys,
        policy: FallbackPolicy,
        claims: FallbackClaims,
        _home: tempdir::Home,
    }

    mod tempdir {
        pub(super) struct Home(pub(super) std::path::PathBuf);
        impl Home {
            pub(super) fn new() -> Self {
                let p =
                    std::env::temp_dir().join(format!("buzz-fallback-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&p).unwrap();
                Self(p)
            }
        }
        impl Drop for Home {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    async fn world() -> World {
        let (relay, url) = FakeRelay::start().await;
        let agent = Keys::generate();
        let agent_hex = agent.public_key().to_hex();
        let owner = Keys::generate();
        let friend = Keys::generate();
        let channel = Uuid::new_v4();
        relay.seed_members(
            channel,
            &[
                (&owner.public_key().to_hex(), "owner"),
                (&friend.public_key().to_hex(), "member"),
            ],
        );
        relay.seed_profile(
            &friend.public_key().to_hex(),
            json!([]),
            r#"{"name":"Friend"}"#,
        );
        let policy = FallbackPolicy::new(
            RespondTo::Allowlist,
            Some(owner.public_key().to_hex()),
            &HashSet::from([friend.public_key().to_hex()]),
            &HashSet::new(),
        )
        .unwrap();
        let home = tempdir::Home::new();
        World {
            relay,
            rest: RestClient {
                http: reqwest::Client::new(),
                base_url: url,
                keys: agent,
                auth_tag_json: None,
            },
            agent_hex,
            channel,
            owner,
            friend,
            policy,
            claims: FallbackClaims::new(home.0.join("claims")),
            _home: home,
        }
    }

    impl World {
        fn message(&self, from: &Keys, text: &str, tags: Vec<Tag>) -> BatchEvent {
            let mut all = vec![Tag::parse(["h", &self.channel.to_string()]).unwrap()];
            all.extend(tags);
            BatchEvent {
                fallback_exempt: false,
                event: EventBuilder::new(Kind::Custom(9), text)
                    .tags(all)
                    .sign_with_keys(from)
                    .unwrap(),
                prompt_tag: "test".into(),
                received_at: std::time::Instant::now(),
                edit: None,
            }
        }

        fn mention(&self, from: &Keys, text: &str) -> BatchEvent {
            self.message(
                from,
                text,
                vec![Tag::parse(["p", &self.agent_hex]).unwrap()],
            )
        }

        fn batch(&self, events: Vec<BatchEvent>) -> FlushBatch {
            FlushBatch {
                channel_id: self.channel,
                scope: SessionScope::Conversation {
                    channel_id: self.channel,
                },
                events,
                cancelled_events: vec![],
                cancel_reason: None,
            }
        }

        async fn deliver(&self, trigger: &BatchEvent, is_dm: bool) -> FallbackOutcome {
            deliver_fallback(
                &self.rest,
                &self.claims,
                &self.policy,
                self.channel,
                trigger,
                is_dm,
            )
            .await
        }

        fn owed(&self, events: Vec<BatchEvent>, is_dm: bool) -> Vec<String> {
            owed_replies(&self.batch(events), &self.policy, &self.agent_hex, is_dm)
                .into_iter()
                .map(|e| e.event.content)
                .collect()
        }
    }

    fn tag_values<'a>(event: &'a Value, name: &str) -> Vec<&'a str> {
        event["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t[0] == name)
            .filter_map(|t| t[1].as_str())
            .collect()
    }

    #[test]
    fn only_a_natural_end_turn_without_tool_calls_is_silent() {
        assert!(turn_is_silent(&StopReason::EndTurn, 0));
        // A tool call (a reply, or a reaction as the deliberate skip) may
        // already have answered.
        assert!(!turn_is_silent(&StopReason::EndTurn, 1));
        for stop in [
            StopReason::Cancelled,
            StopReason::MaxTokens,
            StopReason::MaxTurnRequests,
            StopReason::Refusal,
        ] {
            assert!(!turn_is_silent(&stop, 0), "{stop:?}");
        }
    }

    #[test]
    fn policy_names_only_the_owner_and_the_allowlist() {
        let team = HashSet::from(["cc".repeat(32)]);
        let listed = HashSet::from(["bb".repeat(32), "cc".repeat(32)]);
        let owner = Some("aa".repeat(32));
        let me = "dd".repeat(32);
        assert!(FallbackPolicy::new(RespondTo::Nobody, owner.clone(), &listed, &team).is_none());
        let anyone = FallbackPolicy::new(RespondTo::Anyone, owner.clone(), &listed, &team).unwrap();
        assert!(anyone.names(&"aa".repeat(32), &me));
        // `anyone` admits every channel author, but only the owner is owed.
        assert!(!anyone.names(&"bb".repeat(32), &me));
        assert!(!anyone.names(&"ee".repeat(32), &me));
        let allow = FallbackPolicy::new(RespondTo::Allowlist, owner, &listed, &team).unwrap();
        assert!(allow.names(&"bb".repeat(32), &me));
        // A configured teammate agent never is, even when allowlisted.
        assert!(!allow.names(&"cc".repeat(32), &me));
    }

    #[tokio::test]
    async fn requests_are_tracked_one_by_one() {
        let w = world().await;
        let stranger = Keys::generate();
        let agent_event = w.message(
            &w.friend,
            "@agent from an attested agent",
            vec![
                Tag::parse(["p", &w.agent_hex]).unwrap(),
                Tag::parse(["auth", &"ab".repeat(32), "", &"cd".repeat(64)]).unwrap(),
            ],
        );
        // Two people in one thread: the owner's question and the friend's
        // later mention are separate requests; neither replaces the other.
        let root = "ab".repeat(32);
        let in_thread = |from: &Keys, text: &str| {
            w.message(
                from,
                text,
                vec![
                    Tag::parse(["p", &w.agent_hex]).unwrap(),
                    Tag::parse(["e", &root, "", "reply"]).unwrap(),
                ],
            )
        };
        assert_eq!(
            w.owed(
                vec![
                    in_thread(&w.owner, "question?"),
                    in_thread(&w.friend, "thanks")
                ],
                false
            ),
            ["question?", "thanks"]
        );
        // A channel message needs an explicit mention; a DM does not.
        assert!(w
            .owed(vec![w.message(&w.owner, "chatter", vec![])], false)
            .is_empty());
        assert_eq!(
            w.owed(vec![w.message(&w.owner, "dm question", vec![])], true),
            ["dm question"]
        );
        // Unlisted authors and agents are never owed.
        assert!(w.owed(vec![w.mention(&stranger, "hi")], false).is_empty());
        assert!(w.owed(vec![agent_event], true).is_empty());
        // A request carried over from an interrupted turn is still owed.
        let mut b = w.batch(vec![w.mention(&w.friend, "new")]);
        b.cancelled_events = vec![w.mention(&w.owner, "carried")];
        let owed: Vec<String> = owed_replies(&b, &w.policy, &w.agent_hex, false)
            .into_iter()
            .map(|e| e.event.content)
            .collect();
        assert_eq!(owed, ["carried", "new"]);
    }

    #[tokio::test]
    async fn fallback_is_the_fixed_sentence_in_the_requesters_thread() {
        let w = world().await;
        let trigger = w.mention(&w.friend, "@agent help");
        let trigger_id = trigger.event.id.to_hex();

        let outcome = w.deliver(&trigger, false).await;

        let posted = w.relay.messages();
        assert_eq!(posted.len(), 1);
        let posted = &posted[0];
        assert_eq!(
            outcome,
            FallbackOutcome::Posted(posted["id"].as_str().unwrap().into())
        );
        assert_eq!(posted["content"], FALLBACK_TEXT);
        assert_eq!(posted["pubkey"], w.agent_hex);
        assert_eq!(tag_values(posted, "h"), [w.channel.to_string()]);
        // A top-level request starts its own thread: a direct reply to it.
        assert_eq!(tag_values(posted, "e"), [trigger_id.as_str()]);
        // Only the requester is addressed.
        assert_eq!(tag_values(posted, "p"), [w.friend.public_key().to_hex()]);
        assert_eq!(tag_values(posted, FALLBACK_TAG), [trigger_id.as_str()]);
    }

    #[tokio::test]
    async fn top_level_dm_is_answered_at_the_top_level() {
        let w = world().await;
        let trigger = w.message(&w.owner, "hello", vec![]);
        assert!(matches!(
            w.deliver(&trigger, true).await,
            FallbackOutcome::Posted(_)
        ));
        assert!(tag_values(&w.relay.messages()[0], "e").is_empty());
    }

    #[tokio::test]
    async fn agents_without_an_auth_tag_are_still_not_people() {
        let w = world().await;
        // An allowlisted sibling whose profile carries no auth tag but says
        // it is a bot, and one whose channel role is bot.
        let sibling = Keys::generate();
        let bot_role = Keys::generate();
        let mut policy = w.policy.clone();
        policy.allowlist.insert(sibling.public_key().to_hex());
        policy.allowlist.insert(bot_role.public_key().to_hex());
        w.relay.seed_members(
            w.channel,
            &[
                (&w.owner.public_key().to_hex(), "owner"),
                (&sibling.public_key().to_hex(), "member"),
                (&bot_role.public_key().to_hex(), "bot"),
            ],
        );
        w.relay
            .seed_profile(&sibling.public_key().to_hex(), json!([]), r#"{"bot":true}"#);
        w.relay
            .seed_profile(&bot_role.public_key().to_hex(), json!([]), "{}");
        // The seeded roster is the newest 39002 the fake answers first? Make
        // it the only one.
        w.relay.with(|r| {
            let first = r.events.iter().position(|e| e["kind"] == 39002).unwrap();
            r.events.remove(first);
        });
        for who in [&sibling, &bot_role] {
            let trigger = w.mention(who, "@agent");
            let outcome =
                deliver_fallback(&w.rest, &w.claims, &policy, w.channel, &trigger, false).await;
            assert_eq!(outcome, FallbackOutcome::NotEligible);
        }
        assert!(w.relay.messages().is_empty());
    }

    #[tokio::test]
    async fn unreadable_roster_or_relay_posts_nothing() {
        let w = world().await;
        let trigger = w.mention(&w.friend, "@agent");
        w.relay.with(|r| r.fail_kinds = vec![39002]);
        assert_eq!(
            w.deliver(&trigger, false).await,
            FallbackOutcome::NotEligible
        );
        w.relay.with(|r| r.fail_kinds = vec![0]);
        assert_eq!(
            w.deliver(&trigger, false).await,
            FallbackOutcome::NotEligible
        );
        w.relay.with(|r| r.fail_kinds = vec![9]);
        assert!(matches!(
            w.deliver(&trigger, false).await,
            FallbackOutcome::Failed(_)
        ));
        assert!(w.relay.messages().is_empty());
        assert_eq!(w.relay.with(|r| r.publishes), 0);
    }

    #[tokio::test]
    async fn redelivered_request_is_answered_once() {
        let w = world().await;
        let trigger = w.mention(&w.friend, "@agent");
        assert!(matches!(
            w.deliver(&trigger, false).await,
            FallbackOutcome::Posted(_)
        ));
        assert_eq!(
            w.deliver(&trigger, false).await,
            FallbackOutcome::AlreadyPosted
        );
        assert_eq!(w.relay.messages().len(), 1);
    }

    #[tokio::test]
    async fn lost_acknowledgement_is_reconciled_without_a_duplicate() {
        let w = world().await;
        w.relay.with(|r| r.lose_acks = 1);
        let trigger = w.mention(&w.friend, "@agent");

        let outcome = w.deliver(&trigger, false).await;

        let posted = w.relay.messages();
        assert_eq!(posted.len(), 1, "exactly one fallback on the relay");
        assert_eq!(
            outcome,
            FallbackOutcome::Posted(posted[0]["id"].as_str().unwrap().into())
        );
        // Found by id after the lost acknowledgement; never sent again.
        assert_eq!(w.relay.with(|r| r.publishes), 1);
    }

    #[tokio::test]
    async fn racing_deliveries_and_a_restart_mid_publish_post_once() {
        let w = world().await;
        let trigger = w.mention(&w.friend, "@agent");
        let claim_file = w.claims.dir.join(trigger.routing_event_id());
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        w.relay.with(|r| r.hold_publish = Some(gate.clone()));
        // A restarted process: a fresh claims handle on the same home.
        let restarted = FallbackClaims::new(w.claims.dir.clone());

        let (first, others) = tokio::join!(w.deliver(&trigger, false), async {
            // The first publish is in flight and not yet on the relay.
            // Bounded: without a claim the file never appears.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while !claim_file.exists() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(w.relay.messages().is_empty());
            // Bounded: a second publish would wait on the held relay forever.
            let bound = Duration::from_secs(3);
            let same_process = tokio::time::timeout(bound, w.deliver(&trigger, false))
                .await
                .unwrap_or_else(|_| FallbackOutcome::Failed("second publish attempted".into()));
            let after_restart = tokio::time::timeout(
                bound,
                deliver_fallback(&w.rest, &restarted, &w.policy, w.channel, &trigger, false),
            )
            .await
            .unwrap_or_else(|_| FallbackOutcome::Failed("second publish attempted".into()));
            gate.add_permits(1);
            (same_process, after_restart)
        });

        assert!(matches!(first, FallbackOutcome::Posted(_)), "{first:?}");
        assert_eq!(others, (FallbackOutcome::Claimed, FallbackOutcome::Claimed));
        assert_eq!(w.relay.messages().len(), 1);
        assert_eq!(w.relay.with(|r| r.publishes), 1);
    }

    use std::sync::Arc;
}
