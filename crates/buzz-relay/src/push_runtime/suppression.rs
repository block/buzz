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

impl MatchContext {
    /// Suppression after matching, from the lease author's own state. An
    /// agents-only thread title (NIP-TT) stays quiet when the agents-only
    /// rule is on, even for someone it tags. Otherwise a message that tags
    /// them always wakes, as a mention gets through a mute in the activity
    /// list, and needs no read state; else it is quiet when agents-only with
    /// that rule on, or as [`Self::read_verdict`] says.
    fn verdict(&self, event: &buzz_core::StoredEvent, author: &[u8], author_hex: &str) -> Verdict {
        let agents_only =
            self.skip_agents_only && !buzz_core::attention::earns_attention(&event.event);
        if agents_only && is_thread_title(&event.event) {
            return Verdict::Quiet("agents_only_title");
        }
        if tags_reader(&event.event, author_hex) {
            return Verdict::Wake;
        }
        if agents_only {
            return Verdict::Quiet("agents_only");
        }
        self.read_verdict(event, author)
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

    /// The filter matches `wakes` for `event` that its lease authors' own
    /// state lets through, and whether any verdict was deferred.
    pub(super) fn suppress(
        &self,
        event: &buzz_core::StoredEvent,
        wakes: Vec<buzz_db::push::WakeRequest>,
    ) -> JobMatch {
        if self.suppresses_nothing() {
            return JobMatch {
                wakes,
                deferred: false,
            };
        }
        let mut kept = JobMatch::default();
        for wake in wakes {
            if !self.lease_is_skip_aware(&wake) {
                kept.wakes.push(wake);
                continue;
            }
            match self.verdict(event, &wake.author, &hex::encode(&wake.author)) {
                Verdict::Wake => kept.wakes.push(wake),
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
        matches: &[anyhow::Result<Vec<buzz_db::push::WakeRequest>>],
    ) -> Vec<buzz_db::push::ReadStateProbe> {
        let mut probes: Vec<buzz_db::push::ReadStateProbe> = batch
            .jobs
            .iter()
            .zip(matches)
            .filter_map(|(job, matched)| {
                Some((&job.event, job.event.channel_id?, matched.as_ref().ok()?))
            })
            .flat_map(|(event, channel_id, wakes)| {
                wakes
                    .iter()
                    .filter(|wake| {
                        self.lease_is_skip_aware(wake)
                            && self.verdict(event, &wake.author, &hex::encode(&wake.author))
                                == Verdict::Defer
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
/// matches go through [`MatchContext::suppress`].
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
    if context.read_state.is_none() {
        let probes = context.read_state_probes(batch, &matches);
        context.read_state = load_read_state(state, batch.community, &probes).await;
    }
    batch
        .jobs
        .iter()
        .zip(matches)
        .map(|(job, matched)| matched.map(|wakes| context.suppress(&job.event, wakes)))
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

/// Whether `event` tags `reader_hex` (lowercase) by the mention index's rule:
/// a `p` tag naming them in any case, not workflow owner attribution. This is
/// the exemption from suppression, so a message the mention feed lists for
/// them is never held back.
pub(super) fn tags_reader(event: &nostr::Event, reader_hex: &str) -> bool {
    event.tags.iter().any(|tag| {
        let parts = tag.as_slice();
        parts.first().is_some_and(|name| name == "p")
            && parts
                .get(1)
                .is_some_and(|pubkey| pubkey.eq_ignore_ascii_case(reader_hex))
            && !is_workflow_owner_attribution(event, tag)
    })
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

/// Send-time counterpart of the matcher's mute rule, so a mute or unfollow
/// set after the wake was queued still holds it back. Mute state changes no
/// lease generation, so lease revalidation cannot catch it. Like the matcher,
/// it applies only to a skip-aware lease's wake (the generation fence makes
/// it the lease that matched). The message is read first: a mention gets
/// through with no read-state query, and a message no longer stored sends
/// nothing. A failed read is an error, so the wake retries.
pub(super) async fn wake_muted_since_match(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
    channel: uuid::Uuid,
) -> buzz_db::Result<bool> {
    if !state.config.push_v1_mutes_enabled || !wake.skip_aware {
        return Ok(false);
    }
    match wake_tags_author(state, wake, channel).await? {
        Some(true) => return Ok(false),
        None => return Ok(true),
        Some(false) => {}
    }
    let read_state = state
        .db
        .push_read_state(
            Scope::Channels(wake.community, vec![channel]),
            &[buzz_db::push::ReadStateProbe {
                channel_id: channel,
                event_id: wake.event_id.clone(),
                actor: wake.author.clone(),
            }],
        )
        .await?;
    Ok(read_state.quiet_for(Some(channel), &wake.event_id, &wake.author))
}

/// Whether the wake's stored message tags its lease author, or `None` when the
/// message is no longer stored.
pub(super) async fn wake_tags_author(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
    channel: uuid::Uuid,
) -> buzz_db::Result<Option<bool>> {
    let author_hex = hex::encode(&wake.author);
    Ok(state
        .db
        .get_event_by_id(Scope::Channel(wake.community, channel), &wake.event_id)
        .await?
        .map(|stored| tags_reader(&stored.event, &author_hex)))
}
