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
    /// The read state that decides it did not load: try the job again.
    Defer,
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
        Self {
            agents_only: !buzz_core::attention::earns_attention(event),
            title: is_thread_title(event),
            tagged: tagged_readers(event),
        }
    }

    /// The verdict the message's tags settle without read state, or `None`
    /// when only the reader's read state can. An agents-only thread title
    /// (NIP-TT) stays quiet when the agents-only rule is on, even for someone
    /// it tags. Otherwise a message that tags the reader always wakes, as a
    /// mention gets through a mute in the activity list; else an agents-only
    /// message is quiet with that rule on.
    fn tag_verdict(&self, skip_agents_only: bool, reader_hex: &str) -> Option<Verdict> {
        let agents_only = skip_agents_only && self.agents_only;
        if agents_only && self.title {
            return Some(Verdict::Quiet("agents_only_title"));
        }
        if self.tagged.contains(reader_hex) {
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
    /// scope the message sits in is quiet for them, deferred when that state
    /// did not load. Outside a channel there is no read state to wait on.
    fn read_verdict(&self, event: &buzz_core::StoredEvent, author: &[u8]) -> Verdict {
        let Some(channel) = event.channel_id else {
            return Verdict::Wake;
        };
        match &self.read_state {
            None => Verdict::Defer,
            Some(read_state)
                if read_state.quiet_for(Some(channel), event.event.id.as_bytes(), author) =>
            {
                Verdict::Quiet("v1_muted")
            }
            Some(_) => Verdict::Wake,
        }
    }

    /// The filter matches `wakes` for `job` that its lease authors' own
    /// state lets through, and whether any verdict was deferred. On the job's
    /// last attempt a deferred verdict wakes instead: the job won't be tried
    /// again, and an extra wake costs less than a lost one, as for a lease
    /// that never opted in.
    pub(super) fn suppress(
        &self,
        facts: &MessageFacts,
        job: &buzz_db::push::BatchedMatch,
        wakes: Vec<buzz_db::push::WakeRequest>,
    ) -> JobMatch {
        if self.suppresses_nothing() {
            return JobMatch {
                wakes,
                deferred: false,
            };
        }
        let last_try = job.attempt >= buzz_db::push::MAX_MATCH_ATTEMPTS;
        let mut kept = JobMatch::default();
        for wake in wakes {
            if !self.lease_is_skip_aware(&wake) {
                kept.wakes.push(wake);
                continue;
            }
            match self.verdict(facts, &job.event, &wake.author) {
                Verdict::Wake => kept.wakes.push(wake),
                Verdict::Defer if last_try => {
                    metrics::counter!("buzz_push_deferred_woken_total").increment(1);
                    kept.wakes.push(wake);
                }
                Verdict::Quiet(reason) => {
                    metrics::counter!("buzz_push_quiet_total", "reason" => reason).increment(1);
                }
                Verdict::Defer => kept.deferred = true,
            }
        }
        kept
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

    /// The read state to load before the verdicts, while none is loaded:
    /// one probe per filter match whose verdict waits on it. A message that
    /// tags its reader, or one the agents-only rule settles, needs none.
    pub(super) fn read_state_probes(
        &self,
        batch: &buzz_db::push::ClaimedMatchBatch,
        facts: &[MessageFacts],
        matches: &[anyhow::Result<Vec<buzz_db::push::WakeRequest>>],
    ) -> Vec<buzz_db::push::ReadStateProbe> {
        let mut probes: Vec<buzz_db::push::ReadStateProbe> = batch
            .jobs
            .iter()
            .zip(facts)
            .zip(matches)
            .filter_map(|((job, facts), matched)| {
                Some((
                    &job.event,
                    facts,
                    job.event.channel_id?,
                    matched.as_ref().ok()?,
                ))
            })
            .flat_map(|(event, facts, channel_id, wakes)| {
                wakes
                    .iter()
                    .filter(move |wake| {
                        self.lease_is_skip_aware(wake)
                            && self.verdict(facts, event, &wake.author) == Verdict::Defer
                    })
                    .map(move |wake| buzz_db::push::ReadStateProbe {
                        channel_id,
                        event_id: event.event.id.as_bytes().to_vec(),
                        actor: wake.author.clone(),
                    })
            })
            .collect();
        probes.sort_unstable();
        probes.dedup();
        probes
    }
}

/// The wakes a job owes, and whether some lease's verdict was deferred, so the
/// job goes back for another try once these are queued.
#[derive(Debug, Default)]
pub(super) struct JobMatch {
    pub(super) wakes: Vec<buzz_db::push::WakeRequest>,
    pub(super) deferred: bool,
}

/// Every job's match, filters first. Each job's leases are matched by their
/// filters, then the `/buzz/v1` read state is loaded once for the batch, only
/// for the matched lease authors whose verdict needs it, and then each job's
/// matches go through [`MatchContext::suppress`]. Each message's tags are
/// scanned once ([`MessageFacts`]) for both steps.
pub(super) async fn match_batch(
    state: &AppState,
    batch: &buzz_db::push::ClaimedMatchBatch,
    context: &mut MatchContext,
) -> Vec<anyhow::Result<JobMatch>> {
    let matches: Vec<anyhow::Result<Vec<buzz_db::push::WakeRequest>>> = batch
        .jobs
        .iter()
        .map(|job| match_job(job, context))
        .collect();
    let facts: Vec<MessageFacts> = batch
        .jobs
        .iter()
        .map(|job| context.message_facts(&job.event.event))
        .collect();
    if context.read_state.is_none() {
        let probes = context.read_state_probes(batch, &facts, &matches);
        context.read_state = load_read_state(state, batch.community, &probes).await;
    }
    batch
        .jobs
        .iter()
        .zip(&facts)
        .zip(matches)
        .map(|((job, facts), matched)| matched.map(|wakes| context.suppress(facts, job, wakes)))
        .collect()
}

/// The read state for `probes`, or `None` when it fails to load. Unlike
/// membership and read access, which fail closed, a failed load does not
/// hold the batch back: matches that tag their reader need no read state and
/// still wake, and the rest of each job is deferred to a retry.
pub(super) async fn load_read_state(
    state: &AppState,
    community: buzz_core::CommunityId,
    probes: &[buzz_db::push::ReadStateProbe],
) -> Option<buzz_db::push::PushReadState> {
    if probes.is_empty() {
        return Some(buzz_db::push::PushReadState::default());
    }
    let mut channels: Vec<uuid::Uuid> = probes.iter().map(|probe| probe.channel_id).collect();
    channels.sort_unstable();
    channels.dedup();
    state
        .db
        .push_read_state(Scope::Channels(community, channels), probes)
        .await
        .inspect_err(|e| {
            warn!(%community, "push read state load failed: {e}");
            metrics::counter!("buzz_push_read_state_errors_total").increment(1);
        })
        .ok()
}

/// The pubkeys `event` tags by the mention index's rule, lowercased: a `p`
/// tag naming them in any case, not workflow owner attribution. A tagged
/// reader is exempt from suppression, so a message the mention feed lists for
/// them is never held back.
fn tagged_readers(event: &nostr::Event) -> HashSet<String> {
    event
        .tags
        .iter()
        .filter(|tag| {
            tag.as_slice().first().is_some_and(|name| name == "p")
                && !is_workflow_owner_attribution(event, tag)
        })
        .filter_map(|tag| tag.as_slice().get(1))
        .map(|pubkey| pubkey.to_ascii_lowercase())
        .collect()
}

/// Whether `event` claims to be a thread title (NIP-TT): a top-level kind 9
/// with exactly one tag named `thread-title`, and that tag is
/// `["thread-title", "1"]`.
pub(super) fn is_thread_title(event: &nostr::Event) -> bool {
    let mut titles = event.tags.iter().filter(|tag| {
        tag.as_slice()
            .first()
            .is_some_and(|name| name == "thread-title")
    });
    let one_claim = titles
        .next()
        .is_some_and(|tag| tag.as_slice() == ["thread-title", "1"])
        && titles.next().is_none();
    let replies = event.tags.iter().any(|tag| {
        let parts = tag.as_slice();
        parts.first().is_some_and(|name| name == "e")
            && parts.get(3).is_some_and(|marker| marker == "reply")
    });
    event.kind.as_u16() == 9 && one_claim && !replies
}

/// What the send-time counterpart of the matcher's suppression says about a
/// wake that passed the channel rule ([`send_gate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SendGate {
    Send,
    Hold,
    /// Only the lease author's read state can say: the final check reads it.
    ReadState,
}

impl SendGate {
    /// The read-state lookup a [`SendGate::ReadState`] wake waits on.
    pub(super) fn read_state_probe(
        self,
        wake: &buzz_db::push::ClaimedWake,
    ) -> Option<buzz_db::push::ReadStateProbe> {
        let channel_id = wake.channel_id.filter(|_| self == Self::ReadState)?;
        Some(buzz_db::push::ReadStateProbe {
            channel_id,
            event_id: wake.event_id.clone(),
            actor: wake.author.clone(),
        })
    }
}

/// Send-time counterpart of the matcher's suppression, so a mute, unfollow
/// or setting turned on after the wake was queued still holds it back: mute
/// state and settings change no lease generation, so lease revalidation
/// cannot catch them. Like the matcher, it applies only to a skip-aware
/// lease's wake (the generation fence makes it the lease that matched). It
/// reads `message`, the event the revalidation joined: its tags settle a
/// mention, an agents-only message or title with no query; only the rest
/// waits on the lease author's read state ([`SendGate::ReadState`]).
pub(super) fn send_gate(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
    message: &nostr::Event,
) -> SendGate {
    if !send_suppression_applies(state, wake) {
        return SendGate::Send;
    }
    let facts = MessageFacts::of(message);
    match facts.tag_verdict(
        state.config.push_skip_agents_only_enabled,
        &hex::encode(&wake.author),
    ) {
        Some(Verdict::Quiet(_)) => SendGate::Hold,
        Some(_) => SendGate::Send,
        None if state.config.push_v1_mutes_enabled => SendGate::ReadState,
        None => SendGate::Send,
    }
}

/// Whether `read`, the lease author's read state for `probe`, holds `wake`
/// back. A read that failed holds nothing back: the lookup is optional.
pub(super) fn quiet_by_read_state(
    read: buzz_db::Result<buzz_db::push::PushReadState>,
    wake: &buzz_db::push::ClaimedWake,
    probe: &buzz_db::push::ReadStateProbe,
) -> bool {
    match read {
        Ok(read) => read.quiet_for(Some(probe.channel_id), &probe.event_id, &probe.actor),
        Err(e) => {
            warn!(wake=%wake.id, "push read-state lookup failed, sending: {e}");
            metrics::counter!("buzz_push_read_state_failures_total").increment(1);
            false
        }
    }
}

/// Whether [`send_gate`] can hold `wake` back: its lease is
/// skip-aware and either skip is on.
pub(super) fn send_suppression_applies(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
) -> bool {
    let either_skip_on =
        state.config.push_v1_mutes_enabled || state.config.push_skip_agents_only_enabled;
    wake.skip_aware && either_skip_on
}
