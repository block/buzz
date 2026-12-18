//! Suppression after matching: what a lease author's own state (the
//! agents-only rule and their `/buzz/v1` read state) does to the wakes their
//! filters matched, at match time and again at send time. It only subtracts:
//! it never makes a filter match more.

use super::*;

/// What a lease author's own state says about a message that matched.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Wake,
    /// Held back, for this metric reason.
    Quiet(&'static str),
    /// The read state that decides it is unavailable.
    NeedsReadState,
}

/// What suppression reads from a message's tags, scanned once per message
/// and shared by every lease it matched, at match time and at send time.
#[derive(Debug, Default)]
pub(super) struct MessageFacts {
    /// Agents-only: it earns no person's attention.
    agents_only: bool,
    /// It claims to be a thread title (NIP-TT).
    title: bool,
    /// The pubkeys it tags, lowercased, by the mention index's rule.
    tagged: HashSet<String>,
}

impl MessageFacts {
    pub(super) fn of(event: &nostr::Event) -> Self {
        Self::from_tags(event.kind.as_u16(), &event.tags)
    }

    fn from_tags(kind: u16, tags: &nostr::Tags) -> Self {
        Self {
            agents_only: !buzz_core::attention::tags_earn_attention(tags),
            title: is_thread_title(kind, tags),
            tagged: tagged_readers(tags),
        }
    }

    /// The verdict the message's tags settle without read state, or `None`
    /// when only the reader's read state can. An agents-only thread title
    /// (NIP-TT) stays quiet when the agents-only rule is on, even for someone
    /// it tags. Otherwise a message that tags the reader always wakes, as a
    /// mention gets through a mute in the activity list; else an agents-only
    /// message is quiet with that rule on.
    fn tag_verdict(&self, skip_agents_only: bool, reader_hex: &str) -> Option<Verdict> {
        Self::classify(
            skip_agents_only && self.agents_only,
            self.title,
            self.tagged.contains(reader_hex),
        )
    }

    fn classify(agents_only: bool, title: bool, tagged: bool) -> Option<Verdict> {
        if agents_only && title {
            return Some(Verdict::Quiet("agents_only_title"));
        }
        if tagged {
            return Some(Verdict::Wake);
        }
        agents_only.then_some(Verdict::Quiet("agents_only"))
    }
}

impl MatchContext {
    /// The tags `event` brings to suppression, scanned only when a lease in
    /// the batch is skip-aware, since no other lease reads them.
    pub(super) fn message_facts(&self, event: &nostr::Event) -> MessageFacts {
        if self.skip_aware.is_empty() {
            return MessageFacts::default();
        }
        MessageFacts::of(event)
    }

    /// Suppression after matching, from the lease author's own state: what
    /// the message's tags settle ([`MessageFacts::tag_verdict`]), else what
    /// [`Self::read_verdict`] says.
    fn verdict(
        &self,
        facts: &MessageFacts,
        event: &buzz_core::StoredEvent,
        author: &[u8],
    ) -> Verdict {
        facts
            .tag_verdict(self.skip_agents_only, &hex::encode(author))
            .unwrap_or_else(|| self.read_verdict(event, author))
    }

    /// What the lease author's `/buzz/v1` read state says: quiet when every
    /// scope the message sits in is quiet for them, undecided when that state
    /// did not load. Outside a channel there is no read state to wait on.
    fn read_verdict(&self, event: &buzz_core::StoredEvent, author: &[u8]) -> Verdict {
        let Some(channel) = event.channel_id else {
            return Verdict::Wake;
        };
        match &self.read_state {
            None => Verdict::NeedsReadState,
            Some(read_state)
                if read_state.quiet_for(Some(channel), event.event.id.as_bytes(), author) =>
            {
                Verdict::Quiet("v1_muted")
            }
            Some(_) => Verdict::Wake,
        }
    }

    pub(super) fn split_matches(
        &self,
        job: &buzz_db::push::BatchedMatch,
        wakes: Vec<buzz_db::push::WakeRequest>,
        pending: &mut PendingMutes,
    ) -> Vec<buzz_db::push::WakeRequest> {
        if self.suppresses_nothing() {
            return wakes;
        }
        let facts = self.message_facts(&job.event.event);
        let mut ready = Vec::new();
        for wake in wakes {
            if !self.lease_is_skip_aware(&wake) {
                ready.push(wake);
                continue;
            }
            match self.verdict(&facts, &job.event, &wake.author) {
                Verdict::Quiet(reason) => {
                    metrics::counter!("buzz_push_quiet_total", "reason" => reason).increment(1);
                }
                Verdict::Wake => ready.push(wake),
                Verdict::NeedsReadState => {
                    if let Some(channel_id) = job.event.channel_id {
                        pending
                            .entry(buzz_db::push::ReadStateProbe {
                                channel_id,
                                event_id: wake.event_id.clone(),
                                actor: wake.author.clone(),
                            })
                            .or_default()
                            .push(wake);
                    } else {
                        ready.push(wake);
                    }
                }
            }
        }
        ready
    }

    /// Whether no verdict can hold a wake back, so every filter match wakes
    /// without a per-match look at the message's tags: no lease in the batch
    /// is skip-aware, or the agents-only rule is off and the read state holds
    /// no mutes (as when both settings are off). The read state is loaded
    /// here, so nothing defers either.
    fn suppresses_nothing(&self) -> bool {
        let no_rule_applies = !self.skip_agents_only
            && self
                .read_state
                .as_ref()
                .is_some_and(|read_state| read_state.muted.is_empty());
        self.skip_aware.is_empty() || no_rule_applies
    }

    /// Whether the lease that matched `wake` is skip-aware (NIP-PL
    /// `skip_aware`): its installation presents a wake only from what the
    /// relay would wake it for. Only then may the lease author's own state
    /// hold the wake back; an older phone's lease never carries it.
    fn lease_is_skip_aware(&self, wake: &buzz_db::push::WakeRequest) -> bool {
        self.skip_aware
            .get(wake.author.as_slice())
            .is_some_and(|installations| installations.contains(&wake.installation_id))
    }
}

/// Each probe holds the original installation generations for one reader.
pub(super) type PendingMutes =
    std::collections::BTreeMap<buzz_db::push::ReadStateProbe, Vec<buzz_db::push::WakeRequest>>;

pub(super) fn match_batch(
    batch: &buzz_db::push::ClaimedMatchBatch,
    context: &MatchContext,
    pending: &mut PendingMutes,
) -> Vec<anyhow::Result<Vec<buzz_db::push::WakeRequest>>> {
    batch
        .jobs
        .iter()
        .map(|job| {
            match_job(job, context).map(|mut wakes| {
                wakes.retain(|wake| batch.still_pending(wake));
                context.split_matches(job, wakes, pending)
            })
        })
        .collect()
}

/// Bound the whole optional phase, including pool acquisition and retries.
/// On timeout the delivery worker still checks each unresolved installation.
pub(super) async fn resolve_mutes(
    state: &AppState,
    community: buzz_core::CommunityId,
    mut pending: PendingMutes,
    claim_until: chrono::DateTime<Utc>,
) -> Vec<buzz_db::push::WakeRequest> {
    let budget = (claim_until - Utc::now() - TimeDelta::seconds(1))
        .to_std()
        .unwrap_or_default()
        .min(Duration::from_millis(250));
    let deadline = tokio::time::Instant::now() + budget;
    let probes: Vec<_> = pending.keys().cloned().collect();
    'chunks: for chunk in probes.chunks(256) {
        let mut channels: Vec<_> = chunk.iter().map(|probe| probe.channel_id).collect();
        channels.sort_unstable();
        channels.dedup();
        for _ in 0..2 {
            if tokio::time::Instant::now() >= deadline {
                break 'chunks;
            }
            let lookup = state.db.push_read_state(
                Scope::Channels(community, channels.clone()),
                chunk,
                deadline,
            );
            match tokio::time::timeout_at(deadline, lookup).await {
                Ok(Ok(read)) => {
                    for probe in chunk {
                        if read.quiet_for(Some(probe.channel_id), &probe.event_id, &probe.actor) {
                            if let Some(wakes) = pending.remove(probe) {
                                metrics::counter!("buzz_push_quiet_total", "reason" => "v1_muted")
                                    .increment(wakes.len() as u64);
                            }
                        }
                    }
                    break;
                }
                Ok(Err(error)) => {
                    warn!(%community, %error, "push mute lookup failed");
                    metrics::counter!("buzz_push_read_state_errors_total").increment(1);
                }
                Err(_) => {
                    metrics::counter!("buzz_push_read_state_errors_total").increment(1);
                    break 'chunks;
                }
            }
        }
    }
    pending.into_values().flatten().collect()
}

/// The pubkeys `event` tags by the mention index's rule, lowercased: a `p`
/// tag naming them in any case, not workflow owner attribution. A tagged
/// reader is exempt from suppression, so a message the mention feed lists for
/// them is never held back.
fn tagged_readers(tags: &nostr::Tags) -> HashSet<String> {
    tags.iter()
        .filter(|tag| {
            tag.as_slice().first().is_some_and(|name| name == "p")
                && !buzz_core::filter::workflow_owner_tag(tags, tag)
        })
        .filter_map(|tag| tag.as_slice().get(1))
        .map(|pubkey| pubkey.to_ascii_lowercase())
        .collect()
}

/// Whether `event` claims to be a thread title (NIP-TT): a top-level kind 9
/// with exactly one tag named `thread-title`, and that tag is
/// `["thread-title", "1"]`.
fn is_thread_title(kind: u16, tags: &nostr::Tags) -> bool {
    let mut titles = tags.iter().filter(|tag| {
        tag.as_slice()
            .first()
            .is_some_and(|name| name == "thread-title")
    });
    let one_claim = titles
        .next()
        .is_some_and(|tag| tag.as_slice() == ["thread-title", "1"])
        && titles.next().is_none();
    let replies = tags.iter().any(|tag| {
        let parts = tag.as_slice();
        parts.first().is_some_and(|name| name == "e")
            && parts.get(3).is_some_and(|marker| marker == "reply")
    });
    kind == 9 && one_claim && !replies
}

/// Decide from the already joined event whether to suppress immediately,
/// check mutes with the final fences, or run just those fences.
pub(super) fn final_wake_check(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
    deadline: tokio::time::Instant,
) -> Option<WakeCheck> {
    if wake.channel_id.is_none() || !send_suppression_applies(state, wake) {
        return Some(WakeCheck::Plain);
    }
    let (kind, tags) = wake.source.as_ref()?;
    let facts = MessageFacts::from_tags(*kind, tags);
    match facts.tag_verdict(
        state.config.push_skip_agents_only_enabled,
        &hex::encode(&wake.author),
    ) {
        Some(Verdict::Quiet(_)) => None,
        None if state.config.push_v1_mutes_enabled => Some(WakeCheck::Mutes(deadline)),
        _ => Some(WakeCheck::Plain),
    }
}

pub(super) fn send_suppression_applies(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
) -> bool {
    let either_skip_on =
        state.config.push_v1_mutes_enabled || state.config.push_skip_agents_only_enabled;
    wake.skip_aware && either_skip_on
}

/// Outbox provenance binds the original positive filter match. Recheck
/// access and current suppression before the phone presents the message.
pub(crate) fn preview_allowed(
    candidate: &buzz_db::push::PreviewCandidate,
    skip_agents_only: bool,
) -> bool {
    if !buzz_core::filter::reader_authorized_for_kind(candidate.kind, || candidate.reader_tag)
        || (candidate.needs_mention && !candidate.mentioned)
    {
        return false;
    }
    match MessageFacts::classify(
        skip_agents_only && candidate.agents_only,
        candidate.title,
        candidate.tagged,
    ) {
        Some(Verdict::Wake) => true,
        Some(_) => false,
        None => !candidate.quiet,
    }
}
