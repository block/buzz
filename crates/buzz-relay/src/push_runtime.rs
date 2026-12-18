//! Durable NIP-PL event matcher and gateway delivery worker.

use buzz_db::Scope;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use buzz_core::filter::{
    filters_match, is_workflow_owner_attribution, reader_authorized_for_event,
};
use chrono::{TimeDelta, Utc};
use nostr::Filter;
use serde::{Deserialize, Serialize};
use tracing::{debug, error, warn};

use crate::{
    handlers::{
        push_lease::Subscription,
        system_channels::{filter_channel_scope, NamedOnlyChannels},
    },
    nip98::nip98_header,
    state::AppState,
};

// Dropping a SQLx transaction rolls it back; committed claims remain leased
// until expiry. Dropping HTTP cannot recall requests already accepted by the
// gateway. Do not acknowledge, delete, or retry a job merely on cancellation.
async fn run_push_task(
    enabled: bool,
    cancel: &tokio_util::sync::CancellationToken,
    work: impl std::future::Future<Output = ()>,
) {
    if !enabled {
        return;
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {},
        _ = work => {},
    }
}

const CLAIM_SECS: i64 = 30;
const EVENT_USEFUL_SECS: i64 = 3600;
const MAX_ATTEMPTS: i32 = 8;
/// Upper bound on one claimed matcher batch. Bounded well under
/// `get_events_by_ids`' 500-id batch-fetch contract.
const MATCH_BATCH_LIMIT: i64 = 64;
/// Idle poll floor and ceiling. An idle matcher previously issued a claim
/// transaction every 250ms forever; backing off to the ceiling folds that
/// steady-state cost while keeping first-message latency at the floor.
const IDLE_POLL_FLOOR: Duration = Duration::from_millis(250);
const IDLE_POLL_CEILING: Duration = Duration::from_secs(2);
/// Cadence of the poison-job sweep, which lives off the claim path: its scan
/// is not served by the due partial index, so running it inside every claim
/// made claims slower exactly when a backlog needed them fastest.
const REAP_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Serialize)]
struct DeliveryRequest<'a> {
    v: u8,
    endpoint_grant: &'a str,
    request_id: uuid::Uuid,
    expires_at: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
enum DeliveryResponse {
    Accepted,
    InvalidEndpoint {
        generation: i64,
        invalid_at: Option<i64>,
    },
    Retry {
        retry_after_seconds: Option<i64>,
    },
}

/// Continuously claim accepted events in per-community batches and match
/// them against active leases (T2b). One batch costs one claim statement,
/// one event load, one lease scan, one membership scan, and one wake-enqueue
/// transaction — plus one complete/retry statement each — regardless of
/// batch size or how many (event, lease) pairs match.
pub async fn run_matcher(state: Arc<AppState>) {
    run_push_task(
        state.config.push_enabled,
        &state.push_cancel,
        matcher_loop(&state),
    )
    .await;
}

async fn matcher_loop(state: &AppState) {
    let mut idle_delay = IDLE_POLL_FLOOR;
    let mut last_reap = tokio::time::Instant::now();
    loop {
        if last_reap.elapsed() >= REAP_INTERVAL {
            match state.db.reap_exhausted_push_matches(Scope::Fleet).await {
                Ok(reaped) if reaped > 0 => warn!(reaped, "reaped exhausted push match jobs"),
                Ok(_) => {}
                Err(e) => error!("push match reap failed: {e}"),
            }
            last_reap = tokio::time::Instant::now();
        }
        let until = Utc::now() + TimeDelta::seconds(CLAIM_SECS);
        match state
            .db
            .claim_due_push_match_batch(Scope::Fleet, MATCH_BATCH_LIMIT, until)
            .await
        {
            Ok(Some(batch)) => {
                idle_delay = IDLE_POLL_FLOOR;
                process_match_batch(state, batch).await;
            }
            Ok(None) => {
                tokio::time::sleep(idle_delay).await;
                idle_delay = (idle_delay * 2).min(IDLE_POLL_CEILING);
            }
            Err(e) => {
                error!("push matcher claim failed: {e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

/// Per-batch state shared by every job: the community's active leases, the
/// exact (channel, lease author) membership pairs the jobs can consult, the
/// batch's named-only channels (system channels and any type added later), and
/// its listed channels, where a mention reaches a non-member, and, for the
/// mentionable groups the batch's events tag with `g`, which of the people
/// the leases can match on are members (hex), and how many more members
/// each event mentions for `p_tags_max`.
struct MatchContext {
    leases: Vec<buzz_db::push::MatchLease>,
    memberships: std::collections::HashSet<(uuid::Uuid, Vec<u8>)>,
    named_only: NamedOnlyChannels,
    listed: std::collections::HashSet<uuid::Uuid>,
    group_members: HashMap<uuid::Uuid, Vec<String>>,
    group_counts: HashMap<nostr::EventId, u64>,
}

/// Which of `groups` may be mentioned right now: mentionable groups of the
/// community that exist and are not archived, and none while the relay's
/// mentionable-groups switch is off. A `g` tag naming any other group is
/// ignored, so push never reaches more people than the switch and the
/// group's owners allow.
async fn mentionable_groups(
    state: &AppState,
    community: buzz_core::CommunityId,
    groups: &[uuid::Uuid],
) -> buzz_db::Result<Vec<uuid::Uuid>> {
    if !state.config.mentionable_groups || groups.is_empty() {
        return Ok(Vec::new());
    }
    state
        .db
        .mentionable_groups_among(Scope::Channels(community, groups.to_vec()))
        .await
}

/// The people a lease can be matched on: its author, and every pubkey a
/// subscription or ignore filter of it names in `#p`. Only these can make a
/// group mention change a lease's outcome, so only they are looked up in the
/// groups, never a group's whole roster.
fn lease_candidates(leases: &[buzz_db::push::MatchLease]) -> (Vec<Vec<u8>>, Option<u64>) {
    let mut candidates: HashSet<Vec<u8>> = HashSet::new();
    let mut p_tags_max: Option<u64> = None;
    for lease in leases {
        candidates.insert(lease.author.clone());
        let Ok(subscriptions) =
            serde_json::from_value::<Vec<Subscription>>(lease.subscriptions.clone())
        else {
            continue;
        };
        for sub in &subscriptions {
            if let Some(suppress) = &sub.suppress {
                p_tags_max =
                    Some(p_tags_max.map_or(suppress.p_tags_max, |m| m.max(suppress.p_tags_max)));
            }
            for filter in std::iter::once(&sub.filter).chain(&sub.ignore) {
                for value in filter
                    .get("#p")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(key) = value.as_str().and_then(|v| hex::decode(v).ok()) {
                        if key.len() == 32 {
                            candidates.insert(key);
                        }
                    }
                }
            }
        }
    }
    (candidates.into_iter().collect(), p_tags_max)
}

/// The group side of a batch's [`MatchContext`]: of the mentionable groups
/// the jobs tag, which lease candidates are members, and for each event, when
/// some subscription suppresses by `p_tags_max`, how many members it mentions
/// beyond its `p` tags and author, counted no further than the largest
/// `p_tags_max` + 1. Both reads are bounded by the leases, not the groups'
/// size.
async fn group_mentions_context(
    state: &AppState,
    batch: &buzz_db::push::ClaimedMatchBatch,
    leases: &[buzz_db::push::MatchLease],
) -> buzz_db::Result<(
    HashMap<uuid::Uuid, Vec<String>>,
    HashMap<nostr::EventId, u64>,
)> {
    let community = batch.community;
    let mentioned: Vec<uuid::Uuid> = batch
        .jobs
        .iter()
        .flat_map(|job| crate::handlers::groups::mentioned_groups_lenient(&job.event))
        .collect();
    let mut groups = mentionable_groups(state, community, &mentioned).await?;
    groups.sort_unstable();
    groups.dedup();
    if groups.is_empty() {
        return Ok((HashMap::new(), HashMap::new()));
    }
    let (candidates, p_tags_max) = lease_candidates(leases);
    let mut members: HashMap<uuid::Uuid, Vec<String>> = HashMap::new();
    for (group, pubkey) in state
        .db
        .membership_pairs(Scope::Channels(community, groups.clone()), &candidates)
        .await?
    {
        members.entry(group).or_default().push(hex::encode(pubkey));
    }
    let mut counts = HashMap::new();
    let Some(p_tags_max) = p_tags_max else {
        return Ok((members, counts));
    };
    let cap = i64::try_from(p_tags_max.saturating_add(1)).unwrap_or(i64::MAX);
    for job in &batch.jobs {
        let mut tagged: Vec<uuid::Uuid> =
            crate::handlers::groups::mentioned_groups_lenient(&job.event)
                .into_iter()
                .filter(|group| groups.binary_search(group).is_ok())
                .collect();
        if tagged.is_empty()
            || !crate::handlers::groups::mentions_groups(u32::from(job.event.event.kind.as_u16()))
        {
            continue;
        }
        tagged.sort_unstable();
        tagged.dedup();
        let event = &job.event.event;
        let excluded: Vec<Vec<u8>> = mentioned_readers(event)
            .into_iter()
            .filter_map(|reader| hex::decode(reader).ok())
            .chain(std::iter::once(event.pubkey.to_bytes().to_vec()))
            .collect();
        let count = state
            .db
            .count_members_among(Scope::Channels(community, tagged), &excluded, cap)
            .await?;
        counts.insert(event.id, count.max(0) as u64);
    }
    Ok((members, counts))
}

/// The people an event mentions as push sees it: its `p` tags plus every
/// current member of a mentionable group it tags with `g`, exactly as if the
/// author had tagged them one by one (never the author for a group).
///
/// Matching reads this set rather than a copy of the event with one `p` tag
/// per member: a group can have thousands of members, and a copy would be
/// walked again for every lease's `#p` filter and every subscription's
/// `p_tags_max`, costing members × leases per message.
struct Recipients<'a> {
    /// Every distinct mentioned pubkey (hex), group members included.
    readers: HashSet<&'a str>,
    /// The number `p_tags_max` compares: the event's own `p` tags, as
    /// counted without groups, plus each group member they did not name
    /// (the batch's bounded count).
    count: u64,
    /// Whether groups added anyone, so `#p` filters need the set.
    expanded: bool,
}

impl<'a> Recipients<'a> {
    fn of(
        stored: &'a buzz_core::StoredEvent,
        group_members: &'a HashMap<uuid::Uuid, Vec<String>>,
        group_count: u64,
        author: &'a str,
    ) -> Self {
        let mut readers = mentioned_readers(&stored.event);
        let count = stored
            .event
            .tags
            .iter()
            .filter(|t| {
                t.as_slice().first().is_some_and(|name| name == "p")
                    && !is_workflow_owner_attribution(&stored.event, t)
            })
            .count() as u64
            + group_count;
        let mut expanded = false;
        if !group_members.is_empty() {
            for group in crate::handlers::groups::mentioned_groups_lenient(stored) {
                for member in group_members.get(&group).into_iter().flatten() {
                    // Writing to a group does not mention its author.
                    if member != author && readers.insert(member.as_str()) {
                        expanded = true;
                    }
                }
            }
        }
        Self {
            readers,
            count,
            expanded,
        }
    }

    /// Whether `filter` matches `stored` with these recipients as its `p`
    /// tags. A `#p` constraint is a set lookup for each of the filter's
    /// values; the rest of the filter is matched against the event as sent.
    fn filter_matches(&self, filter: &Filter, stored: &buzz_core::StoredEvent) -> bool {
        let p = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
        let wanted = match filter.generic_tags.get(&p) {
            Some(wanted) if self.expanded => wanted,
            _ => return filters_match(std::slice::from_ref(filter), stored),
        };
        if !wanted
            .iter()
            .any(|value| self.readers.contains(value.as_str()))
        {
            return false;
        }
        let mut rest = filter.clone();
        rest.generic_tags.remove(&p);
        filters_match(std::slice::from_ref(&rest), stored)
    }
}

async fn load_match_context(
    state: &AppState,
    batch: &buzz_db::push::ClaimedMatchBatch,
) -> anyhow::Result<MatchContext> {
    let leases = state
        .db
        .active_push_match_leases(Scope::Community(batch.community))
        .await?;
    let mut channels: Vec<uuid::Uuid> = batch
        .jobs
        .iter()
        .filter_map(|job| job.event.channel_id)
        .collect();
    channels.sort_unstable();
    channels.dedup();
    let mut authors: Vec<Vec<u8>> = leases.iter().map(|lease| lease.author.clone()).collect();
    authors.sort_unstable();
    authors.dedup();
    let memberships = state
        .db
        .membership_pairs(
            Scope::Channels(batch.community, channels.to_vec()),
            &authors,
        )
        .await?
        .into_iter()
        .collect();
    let named_only = NamedOnlyChannels::from_typed(
        state
            .db
            .named_only_channels_among(Scope::Channels(batch.community, channels.to_vec()))
            .await?,
    );
    let listed = state
        .db
        .listed_channels_among(Scope::Channels(batch.community, channels.to_vec()))
        .await?
        .into_iter()
        .collect();
    let (group_members, group_counts) = group_mentions_context(state, batch, &leases).await?;
    Ok(MatchContext {
        leases,
        memberships,
        named_only,
        listed,
        group_members,
        group_counts,
    })
}

async fn process_match_batch(state: &AppState, batch: buzz_db::push::ClaimedMatchBatch) {
    let community = batch.community;
    let context = match load_match_context(state, &batch).await {
        Ok(context) => context,
        Err(e) => {
            // Shared context failed to load, so no job was evaluated: release
            // the whole batch for retry. Jobs that keep failing are reaped by
            // the periodic sweep once their attempts are exhausted.
            warn!(%community, "push match context load failed: {e}");
            metrics::counter!("buzz_push_match_jobs_total", "result" => "context_error")
                .increment(batch.jobs.len() as u64);
            let ids: Vec<Vec<u8>> = batch
                .jobs
                .iter()
                .map(|job| job.event.event.id.as_bytes().to_vec())
                .collect();
            if let Err(e) = state
                .db
                .retry_push_match_batch(
                    Scope::Community(community),
                    batch.claim_id,
                    &ids,
                    Utc::now() + TimeDelta::seconds(2),
                )
                .await
            {
                warn!(%community, "push match batch retry failed: {e}");
            }
            return;
        }
    };
    let mut completed = Vec::new();
    let mut retry = Vec::new();
    // Jobs whose wakes are pending the set-wise enqueue below: their
    // completion is decided by the flush, not by match evaluation.
    let mut pending = Vec::new();
    let mut wakes: Vec<buzz_db::push::WakeRequest> = Vec::new();
    for job in &batch.jobs {
        let match_queue_seconds = Utc::now()
            .signed_duration_since(job.event.received_at)
            .num_milliseconds()
            .max(0) as f64
            / 1_000.0;
        metrics::histogram!("buzz_push_match_queue_seconds").record(match_queue_seconds);
        let event_id = job.event.event.id.as_bytes().to_vec();
        match match_job(job, &context) {
            Ok(job_wakes) if job_wakes.is_empty() => {
                metrics::counter!("buzz_push_match_jobs_total", "result" => "unmatched")
                    .increment(1);
                completed.push(event_id);
            }
            Ok(job_wakes) => {
                metrics::counter!("buzz_push_match_jobs_total", "result" => "matched").increment(1);
                pending.push((event_id, job.attempt));
                wakes.extend(job_wakes);
            }
            Err(e) => {
                metrics::counter!("buzz_push_match_jobs_total", "result" => "error").increment(1);
                warn!(event_id=%job.event.event.id, attempt=job.attempt, "push match failed: {e}");
                if job.attempt >= buzz_db::push::MAX_MATCH_ATTEMPTS {
                    // A poison event/lease must not retry forever or pin
                    // delivered outbox retention through the rematch guard.
                    completed.push(event_id);
                } else {
                    retry.push(event_id);
                }
            }
        }
    }
    // One transaction for every wake in the batch (T2b). InactiveLease and
    // Duplicate outcomes are per-request non-errors; only a failed enqueue
    // transaction sends the contributing jobs back for an idempotent rematch
    // (the outbox dedup key absorbs any wakes that did commit elsewhere).
    match state
        .db
        .enqueue_push_wakes(Scope::Community(community), &wakes)
        .await
    {
        Ok(outcomes) => {
            for outcome in outcomes {
                let result = match outcome {
                    buzz_db::push::EnqueueWakeOutcome::Enqueued(_) => "enqueued",
                    buzz_db::push::EnqueueWakeOutcome::Duplicate(_) => "duplicate",
                    buzz_db::push::EnqueueWakeOutcome::InactiveLease => "inactive_lease",
                };
                metrics::counter!("buzz_push_wakes_total", "result" => result).increment(1);
            }
            completed.extend(pending.into_iter().map(|(event_id, _)| event_id));
        }
        Err(e) => {
            metrics::counter!("buzz_push_wake_enqueue_errors_total").increment(1);
            warn!(%community, "push wake batch enqueue failed: {e}");
            for (event_id, attempt) in pending {
                if attempt >= buzz_db::push::MAX_MATCH_ATTEMPTS {
                    completed.push(event_id);
                } else {
                    retry.push(event_id);
                }
            }
        }
    }
    if let Err(e) = state
        .db
        .complete_push_match_batch(Scope::Community(community), batch.claim_id, &completed)
        .await
    {
        warn!(%community, "push match batch completion failed: {e}");
    }
    if let Err(e) = state
        .db
        .retry_push_match_batch(
            Scope::Community(community),
            batch.claim_id,
            &retry,
            Utc::now() + TimeDelta::seconds(2),
        )
        .await
    {
        warn!(%community, "push match batch retry failed: {e}");
    }
}

/// Pure match evaluation: no DB access. Returns the wake requests this job
/// owes, which the caller flushes set-wise for the whole batch.
fn match_job(
    job: &buzz_db::push::BatchedMatch,
    context: &MatchContext,
) -> anyhow::Result<Vec<buzz_db::push::WakeRequest>> {
    let mut wakes = Vec::new();
    // Members of the mentionable groups the event tags count as `p`-tagged
    // for every mention rule below: `#p` filters, the non-member exception
    // and `p_tags_max`. Authorization still reads the event as sent. The set
    // and the count are built once per event, not per lease or subscription.
    let event_author = job.event.event.pubkey.to_hex();
    let group_count = context
        .group_counts
        .get(&job.event.event.id)
        .copied()
        .unwrap_or(0);
    let recipients = Recipients::of(
        &job.event,
        &context.group_members,
        group_count,
        &event_author,
    );
    let listed = job
        .event
        .channel_id
        .is_some_and(|channel| context.listed.contains(&channel));
    for lease in &context.leases {
        let author_hex = hex::encode(&lease.author);
        if !reader_authorized_for_event(&job.event.event, &author_hex) {
            continue;
        }
        if let Some(channel) = job.event.channel_id {
            if !context
                .memberships
                .contains(&(channel, lease.author.clone()))
                && !(listed && recipients.readers.contains(author_hex.as_str()))
            {
                continue;
            }
        }
        let subscriptions: Vec<Subscription> = serde_json::from_value(lease.subscriptions.clone())?;
        let mut class: Option<&str> = None;
        for sub in &subscriptions {
            let filter: Filter =
                serde_json::from_value(serde_json::Value::Object(sub.filter.clone()))?;
            if !push_filter_authorized_for_event(&filter, &job.event.event, &author_hex)
                || !push_filter_reads_channel(&filter, job.event.channel_id, &context.named_only)
                || !recipients.filter_matches(&filter, &job.event)
            {
                continue;
            }
            let ignored = sub.ignore.iter().any(|raw| {
                serde_json::from_value::<Filter>(serde_json::Value::Object(raw.clone()))
                    .is_ok_and(|f| recipients.filter_matches(&f, &job.event))
            });
            let p_count = recipients.count;
            if ignored
                || sub
                    .suppress
                    .as_ref()
                    .is_some_and(|s| p_count > s.p_tags_max)
            {
                continue;
            }
            if class.is_none_or(|old| class_rank(&sub.class) > class_rank(old)) {
                class = Some(&sub.class);
            }
        }
        let Some(class) = class else { continue };
        let event_deadline = job.event.event.created_at.as_secs() as i64 + EVENT_USEFUL_SECS;
        let expires_at = lease.expires_at.min(event_deadline);
        if expires_at <= Utc::now().timestamp() {
            continue;
        }
        wakes.push(buzz_db::push::WakeRequest {
            author: lease.author.clone(),
            installation_id: lease.installation_id.clone(),
            lease_generation: lease.generation,
            event_id: job.event.event.id.as_bytes().to_vec(),
            class: class.to_string(),
            expires_at,
        });
    }
    Ok(wakes)
}

/// The pubkeys `event` mentions with a `p` tag. Workflow owner attribution
/// is not a mention.
fn mentioned_readers(event: &nostr::Event) -> HashSet<&str> {
    event
        .tags
        .iter()
        .filter(|tag| {
            tag.as_slice().first().is_some_and(|name| name == "p")
                && !is_workflow_owner_attribution(event, tag)
        })
        .filter_map(|tag| tag.content())
        .collect()
}

/// Whether `event` mentions `reader_hex`, by the same rule as matching.
fn mentions_reader(event: &nostr::Event, reader_hex: &str) -> bool {
    mentioned_readers(event).contains(reader_hex)
}

/// Whether a lease filter may push an event in `channel`, by the same rule as
/// REQ: a legacy-type channel is in every filter's scope (membership is
/// checked separately), and a named-only channel is in scope only when the
/// filter names it (see [`crate::handlers::system_channels`]). Lease filters
/// cannot carry `#t` or `#P`, so for push "names it" means `#h`.
fn push_filter_reads_channel(
    filter: &Filter,
    channel: Option<uuid::Uuid>,
    named_only: &NamedOnlyChannels,
) -> bool {
    let Some(channel) = channel else {
        return true;
    };
    if !named_only.ids().contains(&channel) {
        return true;
    }
    filter_channel_scope(filter, &[], named_only).contains(&channel)
}

/// Send-time authorization for every wake class: the lease author still
/// passes the connection gate, and a channel wake still passes the channel
/// rule.
async fn wake_authorized(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
) -> buzz_db::Result<bool> {
    let admission = buzz_db::operator_listener::DeliveryAdmission {
        require_membership: state.config.require_relay_membership,
        allow_owner_membership: state.config.allow_nip_oa_auth,
        require_allowlist: state.config.pubkey_allowlist_enabled,
    };
    if !state
        .db
        .push_author_admitted(author_scope(wake.community, &wake.author)?, admission)
        .await?
    {
        return Ok(false);
    }
    match wake.channel_id {
        Some(channel) => channel_authorizes_wake(state, wake, channel).await,
        None => Ok(true),
    }
}

/// Send-time counterpart of the matcher's channel rule: the lease author is a
/// member, or the event mentions them (by `p`, or by `g` for a mentionable
/// group they are still in) and the channel is still listed.
async fn channel_authorizes_wake(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
    channel: uuid::Uuid,
) -> buzz_db::Result<bool> {
    if state
        .db
        .is_member(Scope::Channel(wake.community, channel), &wake.author)
        .await?
    {
        return Ok(true);
    }
    if state
        .db
        .listed_channels_among(Scope::Channels(wake.community, [channel].to_vec()))
        .await?
        .is_empty()
    {
        return Ok(false);
    }
    let author_hex = hex::encode(&wake.author);
    let Some(stored) = state
        .db
        .get_event_by_id(Scope::Channel(wake.community, channel), &wake.event_id)
        .await?
    else {
        return Ok(false);
    };
    if mentions_reader(&stored.event, &author_hex) {
        return Ok(true);
    }
    group_mentions_reader(state, wake.community, &stored, &wake.author).await
}

/// Whether `event` mentions `reader` through a `g` tag: the reader is
/// currently a member of a mentionable group it tags.
async fn group_mentions_reader(
    state: &AppState,
    community: buzz_core::CommunityId,
    event: &buzz_core::StoredEvent,
    reader: &[u8],
) -> buzz_db::Result<bool> {
    // As at match time, a group mention does not mention its author.
    if event.event.pubkey.to_bytes().as_slice() == reader {
        return Ok(false);
    }
    let tagged = crate::handlers::groups::mentioned_groups_lenient(event);
    if tagged.is_empty() {
        return Ok(false);
    }
    let groups = mentionable_groups(state, community, &tagged).await?;
    if groups.is_empty() {
        return Ok(false);
    }
    Ok(!state
        .db
        .membership_pairs(Scope::Channels(community, groups), &[reader.to_vec()])
        .await?
        .is_empty())
}

/// Match-time counterpart of REQ's filter-level `#p` authorization gate.
/// Kind 1059 is globally stored and leaks recipient activity through wake
/// timing, so a lease may only match gift wraps addressed to its own author.
fn push_filter_authorized_for_event(
    filter: &Filter,
    event: &nostr::Event,
    lease_author_hex: &str,
) -> bool {
    if buzz_core::kind::event_kind_u32(event) != buzz_core::kind::KIND_GIFT_WRAP {
        return true;
    }
    let p = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
    filter.generic_tags.get(&p).is_some_and(|values| {
        !values.is_empty()
            && values.iter().all(|value| value == lease_author_hex)
            && event
                .tags
                .filter(nostr::TagKind::SingleLetter(p))
                .any(|tag| tag.content() == Some(lease_author_hex))
    })
}

/// Continuously claim due wakes and deliver them through the push gateway.
pub async fn run_delivery_worker(state: Arc<AppState>) {
    run_push_task(
        state.config.push_enabled,
        &state.push_cancel,
        delivery_worker_loop(&state),
    )
    .await;
}

async fn delivery_worker_loop(state: &AppState) {
    let http = match buzz_core::http::client_builder()
        .timeout(state.config.push_gateway_timeout)
        .build()
    {
        Ok(http) => http,
        Err(error) => {
            error!(%error, "push HTTP client initialization failed");
            record_delivery("configuration_error");
            return;
        }
    };
    let mut idle_delay = Duration::from_millis(500);
    loop {
        let mut found = false;
        let mut after = None;
        loop {
            let communities = match state
                .db
                .due_push_wake_communities(Scope::Fleet, after)
                .await
            {
                Ok(communities) if communities.is_empty() => break,
                Ok(communities) => communities,
                Err(e) => {
                    error!("push worker discovery failed: {e}");
                    break;
                }
            };
            // Advance even when a candidate loses its work or refuses admission.
            // Busy early communities must not prevent later pages getting a turn.
            after = communities.last().copied();
            for community in communities {
                let until = Utc::now() + TimeDelta::seconds(CLAIM_SECS);
                match state
                    .db
                    .claim_due_push_wakes(Scope::Community(community), 16, until)
                    .await
                {
                    Ok(wakes) => {
                        for wake in wakes {
                            found = true;
                            deliver_one(state, &http, wake).await;
                        }
                    }
                    // Discovery is advisory; admission still enforces lifecycle.
                    Err(e @ buzz_db::DbError::AccessDenied(_)) => {
                        debug!(%community, "push wake claim refused: {e}")
                    }
                    Err(e) => warn!(%community, "push wake claim failed: {e}"),
                }
            }
        }
        if found {
            idle_delay = Duration::from_millis(500);
        } else {
            // Preserve the existing idle cadence without per-community claims.
            tokio::time::sleep(idle_delay).await;
            idle_delay = (idle_delay * 2).min(IDLE_POLL_CEILING);
        }
    }
}

async fn deliver_one(
    state: &AppState,
    http: &reqwest::Client,
    claimed: buzz_db::push::ClaimedWake,
) {
    let outcome = match state
        .db
        .revalidate_push_wake(
            Scope::Community(claimed.community),
            claimed.id,
            claimed.claim_id,
        )
        .await
    {
        Ok(buzz_db::push::RevalidateWakeOutcome::Deliver(wake)) => wake,
        Ok(buzz_db::push::RevalidateWakeOutcome::Suppressed) => {
            let _ = state
                .db
                .fail_push_wake(
                    Scope::Community(claimed.community),
                    claimed.id,
                    claimed.claim_id,
                )
                .await;
            record_delivery("suppressed");
            return;
        }
        Err(e) => {
            warn!(wake=%claimed.id, "push revalidation failed: {e}");
            record_delivery("worker_error");
            return;
        }
    };
    if outcome.attempt == 1 {
        let wake_queue_seconds = Utc::now()
            .signed_duration_since(outcome.queued_at)
            .num_milliseconds()
            .max(0) as f64
            / 1_000.0;
        metrics::histogram!("buzz_push_wake_queue_seconds").record(wake_queue_seconds);
    }
    match wake_authorized(state, &outcome).await {
        Ok(true) => {}
        Ok(false) => {
            let _ = state
                .db
                .fail_push_wake(
                    Scope::Community(outcome.community),
                    outcome.id,
                    outcome.claim_id,
                )
                .await;
            record_delivery("suppressed");
            return;
        }
        Err(e) => {
            warn!(wake=%outcome.id, "push membership revalidation failed: {e}");
            let _ = state
                .db
                .retry_push_wake(
                    Scope::Community(outcome.community),
                    outcome.id,
                    outcome.claim_id,
                    Utc::now() + TimeDelta::seconds(2),
                )
                .await;
            record_delivery("retry");
            return;
        }
    }
    // Membership I/O above can race lease replacement. Re-run the generation
    // fence as the final database operation before transport.
    let outcome = match state
        .db
        .revalidate_push_wake(
            Scope::Community(outcome.community),
            outcome.id,
            outcome.claim_id,
        )
        .await
    {
        Ok(buzz_db::push::RevalidateWakeOutcome::Deliver(wake)) => wake,
        Ok(buzz_db::push::RevalidateWakeOutcome::Suppressed) => {
            let _ = state
                .db
                .fail_push_wake(
                    Scope::Community(outcome.community),
                    outcome.id,
                    outcome.claim_id,
                )
                .await;
            record_delivery("suppressed");
            return;
        }
        Err(e) => {
            warn!(wake=%outcome.id, "final push revalidation failed: {e}");
            record_delivery("worker_error");
            return;
        }
    };
    let serving_write = match buzz_deletion::acquire_serving_write(
        &state.db,
        outcome.community,
        "push_delivery",
    )
    .await
    {
        Ok(guard) => guard,
        Err(error) => {
            warn!(wake=%outcome.id, %error, "push delivery suppressed by community deletion fence");
            let _ = state
                .db
                .fail_push_wake(
                    Scope::Community(outcome.community),
                    outcome.id,
                    outcome.claim_id,
                )
                .await;
            record_delivery("suppressed");
            return;
        }
    };
    let Some(url) = state.config.push_gateway_delivery_url.as_ref() else {
        record_delivery("configuration_error");
        return;
    };
    let body = match delivery_body(&outcome.endpoint_grant, outcome.id, outcome.expires_at) {
        Ok(body) => body,
        Err(error) => {
            warn!(wake=%outcome.id, %error, "push delivery body encoding failed");
            record_delivery("worker_error");
            return;
        }
    };
    let auth = match nip98_header(&state.relay_keypair, url.as_str(), &body) {
        Ok(auth) => auth,
        Err(e) => {
            warn!(wake=%outcome.id, "push auth failed: {e}");
            record_delivery("worker_error");
            return;
        }
    };
    if let Err(error) = serving_write.verify().await {
        warn!(wake=%outcome.id, %error, "push serving lease lost before delivery");
        record_delivery("suppressed");
        return;
    }
    metrics::counter!("buzz_push_gateway_requests_total").increment(1);
    let gateway_started = Instant::now();
    let protected = serving_write
        .protect(send_gateway_request(http, url, body, auth))
        .await;
    metrics::histogram!("buzz_push_gateway_request_seconds")
        .record(gateway_started.elapsed().as_secs_f64());
    let response = match protected {
        Ok(response) => response,
        Err(error) => {
            warn!(wake=%outcome.id, %error, "push serving lease lost during delivery");
            record_delivery("suppressed");
            return;
        }
    };
    match response {
        Ok(r) if r.status().is_success() => match r.json::<DeliveryResponse>().await {
            Ok(DeliveryResponse::Accepted) => {
                let _ = state
                    .db
                    .complete_push_wake(
                        Scope::Community(outcome.community),
                        outcome.id,
                        outcome.claim_id,
                    )
                    .await;
                record_delivery("accepted");
            }
            _ => {
                let _ = state
                    .db
                    .fail_push_wake(
                        Scope::Community(outcome.community),
                        outcome.id,
                        outcome.claim_id,
                    )
                    .await;
                record_delivery("failed");
            }
        },
        Ok(r) if r.status() == reqwest::StatusCode::GONE => {
            match r.json::<DeliveryResponse>().await {
                Ok(DeliveryResponse::InvalidEndpoint {
                    generation,
                    invalid_at,
                }) => {
                    if generation == outcome.lease_generation {
                        if let Ok(scope) = author_scope(outcome.community, &outcome.author) {
                            let _ = state
                                .db
                                .disable_push_endpoint(scope, &outcome.installation_id, generation)
                                .await;
                        }
                    }
                    warn!(wake=%outcome.id, ?invalid_at, "push endpoint permanently invalid");
                }
                _ => warn!(wake=%outcome.id, "invalid closed-protocol 410 response"),
            }
            let _ = state
                .db
                .fail_push_wake(
                    Scope::Community(outcome.community),
                    outcome.id,
                    outcome.claim_id,
                )
                .await;
            record_delivery("invalid_endpoint");
        }
        Ok(r) if r.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE => {
            let delay = match r.json::<DeliveryResponse>().await {
                Ok(DeliveryResponse::Retry {
                    retry_after_seconds,
                }) => retry_after_seconds
                    .filter(|seconds| *seconds > 0)
                    .unwrap_or(2),
                _ => 2,
            };
            record_delivery(retry_or_fail(state, &outcome, delay).await);
        }
        Ok(r) if r.status() == reqwest::StatusCode::TOO_MANY_REQUESTS => {
            record_delivery(retry_or_fail(state, &outcome, 2).await);
        }
        // A timed-out terminal attempt burns the stable request id. Its replay
        // is indistinguishable from another invalid-grant 404, but sending a
        // fresh id would double-deliver and defeat the gateway replay fence.
        // A gateway that is still sending the timed-out attempt answers 503
        // retry instead, so a 404 here means that attempt already finished.
        Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND && outcome.attempt > 1 => {
            let _ = state
                .db
                .complete_push_wake(
                    Scope::Community(outcome.community),
                    outcome.id,
                    outcome.claim_id,
                )
                .await;
            record_delivery("replay_terminal");
        }
        Err(e) if e.is_timeout() || e.is_connect() => {
            record_delivery(retry_or_fail(state, &outcome, 2).await);
        }
        _ => {
            let _ = state
                .db
                .fail_push_wake(
                    Scope::Community(outcome.community),
                    outcome.id,
                    outcome.claim_id,
                )
                .await;
            record_delivery("failed");
        }
    }
    if let Err(error) = serving_write.finish().await {
        warn!(wake=%outcome.id, %error, "failed to release community serving lease after push delivery");
    }
}

fn delivery_body(
    endpoint_grant: &str,
    request_id: uuid::Uuid,
    expires_at: i64,
) -> anyhow::Result<Vec<u8>> {
    Ok(serde_json::to_vec(&DeliveryRequest {
        v: 1,
        endpoint_grant,
        request_id,
        expires_at,
    })?)
}

async fn send_gateway_request(
    http: &reqwest::Client,
    url: &url::Url,
    body: Vec<u8>,
    auth: String,
) -> reqwest::Result<reqwest::Response> {
    http.post(url.clone())
        .header("Authorization", auth)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
}

/// The per-user scope of a lease author stored as raw pubkey bytes.
fn author_scope(community: buzz_core::CommunityId, author: &[u8]) -> buzz_db::Result<Scope> {
    let author = nostr::PublicKey::from_slice(author)
        .map_err(|e| buzz_db::DbError::InvalidData(format!("push lease author: {e}")))?;
    Ok(Scope::User(community, author))
}

fn record_delivery(outcome: &'static str) {
    metrics::counter!("buzz_push_deliveries_total", "outcome" => outcome).increment(1);
}

async fn retry_or_fail(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
    delay: i64,
) -> &'static str {
    if wake.attempt >= MAX_ATTEMPTS {
        let _ = state
            .db
            .fail_push_wake(Scope::Community(wake.community), wake.id, wake.claim_id)
            .await;
        "exhausted"
    } else {
        let secs = delay * (1_i64 << (wake.attempt - 1).clamp(0, 6));
        let _ = state
            .db
            .retry_push_wake(
                Scope::Community(wake.community),
                wake.id,
                wake.claim_id,
                Utc::now() + TimeDelta::seconds(secs),
            )
            .await;
        "retry"
    }
}

fn class_rank(_: &str) -> u8 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Bytes,
        extract::{OriginalUri, State},
        http::HeaderMap,
        routing::post,
        Json, Router,
    };
    use nostr::{EventBuilder, Kind, Tag};
    use serde_json::Value;
    use std::{future::IntoFuture, sync::Arc};
    use tokio::sync::Mutex;

    #[test]
    fn gift_wrap_match_requires_self_p_filter_and_recipient() {
        let recipient = nostr::Keys::generate();
        let other = nostr::Keys::generate();
        let sender = nostr::Keys::generate();
        let recipient_hex = recipient.public_key().to_hex();
        let event = EventBuilder::new(Kind::GiftWrap, "ciphertext")
            .tag(Tag::public_key(other.public_key()))
            .sign_with_keys(&sender)
            .unwrap();
        let self_filter = Filter::new().pubkey(recipient.public_key());
        assert!(!push_filter_authorized_for_event(
            &self_filter,
            &event,
            &recipient_hex
        ));

        let event = EventBuilder::new(Kind::GiftWrap, "ciphertext")
            .tag(Tag::public_key(recipient.public_key()))
            .sign_with_keys(&sender)
            .unwrap();
        assert!(push_filter_authorized_for_event(
            &self_filter,
            &event,
            &recipient_hex
        ));
        assert!(!push_filter_authorized_for_event(
            &Filter::new().author(sender.public_key()),
            &event,
            &recipient_hex
        ));
    }

    #[test]
    fn named_only_channel_pushes_only_to_a_filter_that_names_it() {
        let member = nostr::Keys::generate();
        let outsider = nostr::Keys::generate();
        let sender = nostr::Keys::generate();
        let legacy = uuid::Uuid::new_v4();
        let system = uuid::Uuid::new_v4();
        let future = uuid::Uuid::new_v4();
        let author = |keys: &nostr::Keys| keys.public_key().to_bytes().to_vec();
        let context = |keys: &nostr::Keys, filter: Value| MatchContext {
            leases: vec![buzz_db::push::MatchLease {
                author: author(keys),
                installation_id: "phone".into(),
                generation: 1,
                subscriptions: serde_json::json!([{"filter": filter, "class": "default"}]),
                expires_at: Utc::now().timestamp() + 3600,
            }],
            memberships: [legacy, system, future]
                .into_iter()
                .map(|channel| (channel, author(&member)))
                .collect(),
            named_only: NamedOnlyChannels::from_typed([
                (system, "system".to_owned()),
                (future, "later-type".to_owned()),
            ]),
            listed: Default::default(),
            group_members: Default::default(),
            group_counts: HashMap::new(),
        };
        let job = |channel: Option<uuid::Uuid>| {
            let mut event = EventBuilder::new(Kind::Custom(9), "hi");
            if let Some(channel) = channel {
                event = event.tag(Tag::parse(["h", &channel.to_string()]).unwrap());
            }
            buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event.sign_with_keys(&sender).unwrap(), channel),
                attempt: 1,
            }
        };
        let wakes = |keys: &nostr::Keys, filter: Value, channel| {
            match_job(&job(channel), &context(keys, filter))
                .unwrap()
                .len()
        };
        let names =
            |channel: uuid::Uuid| serde_json::json!({"kinds": [9], "#h": [channel.to_string()]});
        let broad = serde_json::json!({"kinds": [9]});

        // A filter that names no channel reads legacy-type channels and
        // channel-less events, but no named-only channel.
        assert_eq!(wakes(&member, broad.clone(), Some(legacy)), 1, "legacy");
        assert_eq!(wakes(&member, broad.clone(), None), 1, "no channel");
        assert_eq!(
            wakes(&member, broad.clone(), Some(system)),
            0,
            "unnamed system"
        );
        assert_eq!(wakes(&member, broad, Some(future)), 0, "unnamed later type");

        // Naming a named-only channel by #h reads it, as in REQ: a system
        // channel and a later-type channel alike.
        assert_eq!(
            wakes(&member, names(future), Some(future)),
            1,
            "named later type"
        );
        assert_eq!(
            wakes(&member, names(system), Some(system)),
            1,
            "named system"
        );
        assert_eq!(
            wakes(&outsider, names(system), Some(system)),
            0,
            "non-member system"
        );
        // Naming one channel does not widen the filter to another.
        let other = uuid::Uuid::new_v4();
        assert_eq!(wakes(&member, names(other), Some(future)), 0, "other #h");
        // Membership is still required.
        assert_eq!(
            wakes(&outsider, names(future), Some(future)),
            0,
            "non-member"
        );
        assert_eq!(
            wakes(&outsider, names(legacy), Some(legacy)),
            0,
            "non-member legacy"
        );
    }

    #[test]
    fn owner_attribution_is_not_a_mention_but_an_owner_mention_is() {
        let owner = nostr::Keys::generate();
        let agent = nostr::Keys::generate();
        let channel = uuid::Uuid::new_v4();
        let author = |keys: &nostr::Keys| keys.public_key().to_bytes().to_vec();
        // The mobile lease shape: wake on my `p`, ignore what I authored.
        let lease = |keys: &nostr::Keys| {
            let me = keys.public_key().to_hex();
            buzz_db::push::MatchLease {
                author: author(keys),
                installation_id: "phone".into(),
                generation: 1,
                subscriptions: serde_json::json!([{
                    "filter": {"kinds": [9], "#p": [me]},
                    "class": "default",
                    "ignore": [{"kinds": [9], "authors": [me]}],
                }]),
                expires_at: Utc::now().timestamp() + 3600,
            }
        };
        let context = MatchContext {
            leases: vec![lease(&owner), lease(&agent)],
            memberships: [&owner, &agent]
                .into_iter()
                .map(|keys| (channel, author(keys)))
                .collect(),
            named_only: NamedOnlyChannels::default(),
            listed: Default::default(),
            group_members: Default::default(),
            group_counts: HashMap::new(),
        };
        let relay = nostr::Keys::generate();
        let owner_hex = owner.public_key().to_hex();
        let woken = |mentioned: &[&nostr::Keys]| -> Vec<Vec<u8>> {
            let event = EventBuilder::new(Kind::Custom(9), "workflow output")
                .tag(Tag::parse(["p", &owner_hex, "", "owner"]).unwrap())
                .tag(Tag::parse(["buzz:workflow", "true"]).unwrap())
                .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
                .tags(
                    mentioned
                        .iter()
                        .map(|keys| Tag::public_key(keys.public_key())),
                )
                .sign_with_keys(&relay)
                .unwrap();
            let job = buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event, Some(channel)),
                attempt: 1,
            };
            match_job(&job, &context)
                .unwrap()
                .into_iter()
                .map(|wake| wake.author)
                .collect()
        };

        assert_eq!(woken(&[&agent]), vec![author(&agent)], "agent mentioned");
        assert_eq!(woken(&[]), Vec::<Vec<u8>>::new(), "no mention");
        assert_eq!(
            woken(&[&owner, &agent]),
            vec![author(&owner), author(&agent)],
            "owner mentioned too"
        );
        // The hellthread gate counts mentions, not the attribution: one
        // mention passes `p_tags_max: 1`, two do not.
        let gated = |mentioned: &[&nostr::Keys]| {
            let me = agent.public_key().to_hex();
            let context = MatchContext {
                leases: vec![buzz_db::push::MatchLease {
                    subscriptions: serde_json::json!([{
                        "filter": {"kinds": [9], "#p": [me]},
                        "class": "default",
                        "suppress": {"p_tags_max": 1},
                    }]),
                    ..lease(&agent)
                }],
                memberships: [(channel, author(&agent))].into_iter().collect(),
                named_only: NamedOnlyChannels::default(),
                listed: Default::default(),
                group_members: Default::default(),
                group_counts: HashMap::new(),
            };
            let event = EventBuilder::new(Kind::Custom(9), "workflow output")
                .tag(Tag::parse(["p", &owner_hex, "", "owner"]).unwrap())
                .tag(Tag::parse(["buzz:workflow", "true"]).unwrap())
                .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
                .tags(
                    mentioned
                        .iter()
                        .map(|keys| Tag::public_key(keys.public_key())),
                )
                .sign_with_keys(&relay)
                .unwrap();
            let job = buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event, Some(channel)),
                attempt: 1,
            };
            match_job(&job, &context).unwrap().len()
        };
        assert_eq!(gated(&[&agent]), 1, "one mention under the gate");
        assert_eq!(gated(&[&agent, &owner]), 0, "two mentions over the gate");
    }

    /// A non-member's lease wakes only for a message that mentions them in a
    /// listed channel. Mutations: drop the mention check → RED
    /// (plain and someone-else messages wake); drop the listed check →
    /// RED (private, unlisted or system mentions wake); count owner
    /// attribution as a mention → RED.
    #[test]
    fn nonmember_wakes_only_when_mentioned_in_a_listed_channel() {
        let outsider = nostr::Keys::generate();
        let other = nostr::Keys::generate();
        let sender = nostr::Keys::generate();
        let open = uuid::Uuid::new_v4();
        // Private and unlisted channels are simply absent from `listed`.
        let private = uuid::Uuid::new_v4();
        let system = uuid::Uuid::new_v4();
        let me = outsider.public_key().to_hex();
        let context = |filter: Value| MatchContext {
            leases: vec![buzz_db::push::MatchLease {
                author: outsider.public_key().to_bytes().to_vec(),
                installation_id: "phone".into(),
                generation: 1,
                subscriptions: serde_json::json!([{"filter": filter, "class": "default"}]),
                expires_at: Utc::now().timestamp() + 3600,
            }],
            memberships: Default::default(),
            named_only: NamedOnlyChannels::from_typed([(system, "system".to_owned())]),
            listed: [open].into_iter().collect(),
            group_members: Default::default(),
            group_counts: HashMap::new(),
        };
        let wakes = |filter: Value, channel: uuid::Uuid, tags: &[&[&str]]| {
            let event = EventBuilder::new(Kind::Custom(9), "hi")
                .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
                .tags(
                    tags.iter()
                        .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
                )
                .sign_with_keys(&sender)
                .unwrap();
            let job = buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event, Some(channel)),
                attempt: 1,
            };
            match_job(&job, &context(filter)).unwrap().len()
        };
        let mine = serde_json::json!({"kinds": [9], "#p": [me]});
        let broad = serde_json::json!({"kinds": [9]});
        let mention: &[&str] = &["p", &me];
        let other_hex = other.public_key().to_hex();

        assert_eq!(wakes(mine.clone(), open, &[mention]), 1, "mentioned");
        assert_eq!(wakes(broad.clone(), open, &[mention]), 1, "broad lease");
        assert_eq!(wakes(broad.clone(), open, &[]), 0, "plain message");
        assert_eq!(
            wakes(broad.clone(), open, &[&["p", &other_hex]]),
            0,
            "someone else mentioned"
        );
        assert_eq!(
            wakes(
                broad.clone(),
                open,
                &[&["p", &me, "", "owner"], &["buzz:workflow", "true"]]
            ),
            0,
            "owner attribution"
        );
        assert_eq!(wakes(mine.clone(), private, &[mention]), 0, "private");
        assert_eq!(wakes(mine, system, &[mention]), 0, "system");
        assert_eq!(
            wakes(
                serde_json::json!({"kinds": [9], "#h": [system.to_string()]}),
                system,
                &[mention]
            ),
            0,
            "system named by #h"
        );
    }

    /// A large group is matched as a set, never as one `p` tag per member:
    /// the count is the event's own `p` tags plus the batch's count of the
    /// other members (`count_members_among`, which leaves out the author and
    /// members already `p`-tagged), a `#p` filter matches any member, and
    /// the rest of a filter with `#p` still applies to the event as sent.
    /// Mutations: drop the group count, or drop the non-`p` part of a `#p`
    /// filter → RED.
    #[test]
    fn recipients_match_a_large_group_as_a_set() {
        let sender = nostr::Keys::generate();
        let author = sender.public_key().to_hex();
        let named = nostr::Keys::generate().public_key().to_hex();
        let group = uuid::Uuid::new_v4();
        let mut members: Vec<String> = (0..5_000)
            .map(|_| nostr::Keys::generate().public_key().to_hex())
            .collect();
        members.push(author.clone());
        members.push(named.clone());
        let last = members[4_999].clone();
        let event = EventBuilder::new(Kind::Custom(9), "hi")
            .tags([
                Tag::parse(["p", named.as_str()]).unwrap(),
                Tag::parse(["p", named.as_str()]).unwrap(),
                Tag::parse(["g", &group.to_string()]).unwrap(),
                Tag::parse(["t", "news"]).unwrap(),
            ])
            .sign_with_keys(&sender)
            .unwrap();
        let stored = buzz_core::StoredEvent::new(event, Some(uuid::Uuid::new_v4()));
        let group_members: HashMap<uuid::Uuid, Vec<String>> =
            [(group, members)].into_iter().collect();
        let recipients = Recipients::of(&stored, &group_members, 5_000, &author);
        // Two `p` tags as sent, plus 5,000 members; not the author, and not
        // `named` a second time.
        assert_eq!(recipients.count, 5_002);
        assert!(!recipients.readers.contains(author.as_str()));
        let filter = |json: Value| -> Filter { serde_json::from_value(json).unwrap() };
        assert!(recipients.filter_matches(
            &filter(serde_json::json!({"kinds": [9], "#p": [last], "#t": ["news"]})),
            &stored
        ));
        assert!(!recipients.filter_matches(
            &filter(serde_json::json!({"kinds": [9], "#p": [last], "#t": ["other"]})),
            &stored
        ));
        assert!(!recipients.filter_matches(
            &filter(serde_json::json!({"kinds": [9], "#p": [author]})),
            &stored
        ));
    }

    /// A member of a mentionable group the event tags with `g` counts as
    /// `p`-tagged: their `#p` lease matches, the non-member exception lets
    /// them wake in a listed channel, and the deduplicated union of `p`
    /// tags and the batch's count of other group members is what
    /// `p_tags_max` compares, and an ignore filter's `#p` sees group
    /// members as it sees `p` tags. A `g` naming a
    /// group with no members in the context (not mentionable, unknown or
    /// not a UUID) changes nothing.
    /// Mutations: drop the expansion from `match_job`, drop the group count,
    /// match ignore filters without the expansion, or skip the expansion
    /// for the non-member check → RED.
    #[test]
    fn group_members_count_as_mentioned() {
        let reader = nostr::Keys::generate();
        let sender = nostr::Keys::generate();
        let (other, third) = (nostr::Keys::generate(), nostr::Keys::generate());
        let me = reader.public_key().to_hex();
        let (other_hex, third_hex) = (other.public_key().to_hex(), third.public_key().to_hex());
        let open = uuid::Uuid::new_v4();
        let private = uuid::Uuid::new_v4();
        let (team, crew, quiet) = (
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
        );
        let context = |sub: Value, member_of: Option<uuid::Uuid>| MatchContext {
            leases: vec![buzz_db::push::MatchLease {
                author: reader.public_key().to_bytes().to_vec(),
                installation_id: "phone".into(),
                generation: 1,
                subscriptions: serde_json::json!([sub]),
                expires_at: Utc::now().timestamp() + 3600,
            }],
            memberships: member_of
                .map(|channel| (channel, reader.public_key().to_bytes().to_vec()))
                .into_iter()
                .collect(),
            named_only: NamedOnlyChannels::default(),
            listed: [open].into_iter().collect(),
            group_members: [
                (team, vec![me.clone(), other_hex.clone()]),
                (crew, vec![me.clone(), other_hex.clone()]),
            ]
            .into_iter()
            .collect(),
            group_counts: HashMap::new(),
        };
        // `extra` is the batch's bounded count of group members beyond the
        // event's `p` tags and author (`count_members_among`).
        let counted =
            |sub: Value, channel: uuid::Uuid, member: bool, tags: &[&[&str]], extra: u64| {
                let event = EventBuilder::new(Kind::Custom(9), "hi @team")
                    .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
                    .tags(
                        tags.iter()
                            .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
                    )
                    .sign_with_keys(&sender)
                    .unwrap();
                let job = buzz_db::push::BatchedMatch {
                    event: buzz_core::StoredEvent::new(event, Some(channel)),
                    attempt: 1,
                };
                let mut context = context(sub, member.then_some(channel));
                context.group_counts.insert(job.event.event.id, extra);
                match_job(&job, &context).unwrap().len()
            };
        let wakes = |sub: Value, channel: uuid::Uuid, member: bool, tags: &[&[&str]]| {
            counted(sub, channel, member, tags, 0)
        };
        let mine = serde_json::json!({"filter": {"kinds": [9], "#p": [me]}, "class": "default"});
        let broad = serde_json::json!({"filter": {"kinds": [9]}, "class": "default"});
        let (team_id, crew_id, quiet_id) = (team.to_string(), crew.to_string(), quiet.to_string());
        let team_tag: &[&str] = &["g", &team_id];

        assert_eq!(
            wakes(mine.clone(), private, true, &[team_tag]),
            1,
            "member, #p lease"
        );
        assert_eq!(wakes(mine.clone(), private, true, &[]), 0, "no mention");
        assert_eq!(
            wakes(broad.clone(), open, false, &[team_tag]),
            1,
            "non-member, listed"
        );
        assert_eq!(
            wakes(broad.clone(), private, false, &[team_tag]),
            0,
            "non-member, private"
        );
        for tag in [&["g", &quiet_id][..], &["g", "team"][..], &["g"][..]] {
            assert_eq!(wakes(mine.clone(), private, true, &[tag]), 0, "{tag:?}");
        }

        // `p_tags_max` compares the event's `p` tags plus the batch's count
        // of the other group members it mentions: one `p` and one more member
        // is two people, one `p` and two more is three.
        let capped = |max: u64| {
            serde_json::json!({
                "filter": {"kinds": [9], "#p": [me]},
                "class": "default",
                "suppress": {"p_tags_max": max},
            })
        };
        // Only the kinds that mention people expand a group; a channel kind
        // that mentions nobody (kind:9002) does not.
        let job_of = |kind: u16| {
            let event = EventBuilder::new(Kind::Custom(kind), "hi")
                .tag(Tag::parse(["h", &private.to_string()]).unwrap())
                .tag(Tag::parse(["g", &team_id]).unwrap())
                .sign_with_keys(&sender)
                .unwrap();
            buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event, Some(private)),
                attempt: 1,
            }
        };
        let any_kind = serde_json::json!({"filter": {"#p": [me]}, "class": "default"});
        assert_eq!(
            match_job(&job_of(9002), &context(any_kind.clone(), Some(private)))
                .unwrap()
                .len(),
            0,
            "kind:9002 mentions nobody"
        );
        assert_eq!(
            match_job(&job_of(9), &context(any_kind, Some(private)))
                .unwrap()
                .len(),
            1,
            "kind:9 mentions the group"
        );

        let both: &[&[&str]] = &[team_tag, &["g", &crew_id], &["p", &other_hex]];
        assert_eq!(counted(capped(2), private, true, both, 1), 1, "two people");
        let three: &[&[&str]] = &[team_tag, &["g", &crew_id], &["p", &third_hex]];
        assert_eq!(
            counted(capped(2), private, true, three, 2),
            0,
            "three people"
        );

        // A lease whose ignore filter names its own key in `#p` is not woken
        // by a group mention that reaches it, as for a direct `p`.
        let ignoring = serde_json::json!({
            "filter": {"kinds": [9]},
            "class": "default",
            "ignore": [{"#p": [me]}],
        });
        assert_eq!(
            wakes(ignoring.clone(), private, true, &[team_tag]),
            0,
            "ignored through the group"
        );
        assert_eq!(wakes(ignoring, private, true, &[]), 1, "not mentioned");

        // The author of a group mention is not mentioned by it, though they
        // are a member.
        let own = EventBuilder::new(Kind::Custom(9), "hi @team")
            .tag(Tag::parse(["h", &private.to_string()]).unwrap())
            .tag(Tag::parse(["g", &team_id]).unwrap())
            .sign_with_keys(&reader)
            .unwrap();
        let own = buzz_db::push::BatchedMatch {
            event: buzz_core::StoredEvent::new(own, Some(private)),
            attempt: 1,
        };
        assert_eq!(
            match_job(&own, &context(mine.clone(), Some(private)))
                .unwrap()
                .len(),
            0,
            "the author's own group mention"
        );
    }

    async fn capture(
        State(seen): State<Arc<Mutex<Vec<Value>>>>,
        OriginalUri(uri): OriginalUri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Json<Value> {
        let url: url::Url = format!("http://{}{}", headers["host"].to_str().unwrap(), uri)
            .parse()
            .unwrap();
        assert!(!headers.contains_key("x-forwarded-proto"));
        nostr::nips::nip98::verify_auth_header(
            headers["authorization"].to_str().unwrap(),
            &url,
            nostr::nips::nip98::HttpMethod::POST,
            nostr::Timestamp::now(),
            Some(&body),
        )
        .unwrap();
        seen.lock()
            .await
            .push(serde_json::from_slice(&body).unwrap());
        Json(serde_json::json!({"status":"accepted"}))
    }

    #[tokio::test]
    async fn gateway_retries_send_the_same_request_id_over_http() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(
            axum::serve(
                listener,
                Router::new()
                    .route("/v1/deliveries/apns", post(capture))
                    .with_state(seen.clone()),
            )
            .into_future(),
        );
        let url: url::Url = format!("http://{address}/v1/deliveries/apns")
            .parse()
            .unwrap();
        let http = reqwest::Client::new();
        let keys = nostr::Keys::generate();
        let request_id = uuid::Uuid::new_v4();
        for _ in 0..2 {
            let body =
                delivery_body("opaque-grant", request_id, Utc::now().timestamp() + 60).unwrap();
            let auth = nip98_header(&keys, url.as_str(), &body).unwrap();
            let response = send_gateway_request(&http, &url, body, auth).await.unwrap();
            assert!(response.status().is_success());
        }
        server.abort();
        let bodies = seen.lock().await;
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0]["request_id"], request_id.to_string());
        assert_eq!(bodies[1]["request_id"], request_id.to_string());
    }
}

#[cfg(test)]
#[path = "push_runtime/delivery_postgres_tests.rs"]
mod delivery_postgres_tests;

#[cfg(test)]
mod shutdown_tests {
    use super::run_push_task;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn relay_shutdown_stops_both_worker_entry_points() {
        let mut state = crate::state::tests::test_state().await;
        let config = &mut Arc::get_mut(&mut state).unwrap().config;
        Arc::get_mut(config).unwrap().push_enabled = true;
        state.begin_shutdown();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(
                super::run_matcher(state.clone()),
                super::run_delivery_worker(state.clone())
            );
        })
        .await
        .expect("both real workers must honor shutdown before touching dependencies");
    }

    #[tokio::test]
    async fn disabled_or_cancelled_worker_never_polls_work() {
        for enabled in [false, true] {
            let cancel = CancellationToken::new();
            if enabled {
                cancel.cancel();
            }
            run_push_task(enabled, &cancel, async { panic!("worker must not start") }).await;
        }
    }

    #[tokio::test]
    async fn shutdown_drops_in_flight_work_without_waiting_for_it() {
        struct OnDrop(Arc<AtomicBool>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = OnDrop(dropped.clone());
        let (started, ready) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            run_push_task(true, &worker_cancel, async move {
                let _guard = guard;
                started.send(()).unwrap();
                std::future::pending::<()>().await;
            })
            .await;
        });
        ready.await.unwrap();
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(1), worker)
            .await
            .unwrap()
            .unwrap();
        assert!(dropped.load(Ordering::SeqCst));
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::{channel_authorizes_wake, load_match_context, match_job};
    use buzz_db::Scope;
    use nostr::{EventBuilder, Kind, Tag};

    /// Real workflow messages from `RelayActionSink` against mobile-shaped
    /// leases. The owner's attribution `p` tag wakes no one; a mention of the
    /// agent wakes only the agent; a mention of the owner wakes the owner.
    /// Mutation: match push filters against the event's raw tags → RED (the
    /// owner wakes for every message). The batch's lease read returns both
    /// authors' leases and both reach wake generation.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn workflow_messages_wake_whom_they_mention_not_their_owner() {
        use crate::handlers::group_state_postgres_tests::create_channel;
        use buzz_workflow::action_sink::ActionSink;

        let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let host = format!("push-workflow-{}.local", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let owner = nostr::Keys::generate();
        let agent = nostr::Keys::generate();
        let channel = create_channel(&state, &tenant, &owner, &[]).await;
        let owner_bytes = owner.public_key().to_bytes().to_vec();
        let agent_bytes = agent.public_key().to_bytes().to_vec();
        for (bytes, name) in [(&owner_bytes, "Kal"), (&agent_bytes, "Robby")] {
            state
                .db
                .ensure_user(Scope::Home(community), bytes)
                .await
                .expect("ensure user");
            state
                .db
                .update_user_profile(Scope::Home(community), bytes, Some(name), None, None, None)
                .await
                .expect("name user");
        }
        state
            .db
            .add_member(
                Scope::Channel(community, channel),
                &agent_bytes,
                buzz_core::channel::MemberRole::Bot,
                Some(&owner_bytes),
            )
            .await
            .expect("add agent");

        // Mobile's lease for each member: wake on my `p` or anything in the
        // channel, and ignore what I authored.
        for (n, keys) in [&owner, &agent].into_iter().enumerate() {
            let me = keys.public_key().to_hex();
            let ignore = serde_json::json!([{"kinds": [9], "authors": [me]}]);
            let subscriptions = serde_json::json!([
                {"filter": {"kinds": [9], "#p": [me]}, "class": "default", "ignore": ignore},
            ]);
            assert_eq!(
                buzz_db::push::replace_active_lease(
                    state.db.pool(),
                    community,
                    &keys.public_key().to_bytes(),
                    "phone",
                    buzz_db::push::LeaseVersion {
                        source_event_id: &[n as u8 + 1; 32],
                        source_created_at: 10,
                        generation: 1,
                        expires_at: i64::MAX / 2,
                    },
                    buzz_db::push::ActiveLease {
                        endpoint_hash: &[n as u8 + 42; 32],
                        endpoint_grant: "opaque-grant",
                        max_class: "default",
                        subscriptions: &subscriptions,
                    },
                )
                .await
                .expect("activate lease"),
                buzz_db::push::ReplaceLeaseOutcome::Accepted
            );
        }

        let mut jobs = Vec::new();
        for text in [
            "@Robby read the canvas and do what it says.",
            "nothing to see",
            "@Kal the canvas is done.",
        ] {
            let event_id = crate::workflow_sink::RelayActionSink::new(&state)
                .send_message(
                    community,
                    &channel.to_string(),
                    text,
                    text,
                    true,
                    &owner.public_key().to_hex(),
                    None,
                )
                .await
                .expect("send workflow message")
                .event_id;
            let stored = state
                .db
                .get_event_by_id(
                    Scope::Community(community),
                    nostr::EventId::from_hex(&event_id).unwrap().as_bytes(),
                )
                .await
                .expect("load message")
                .expect("stored message");
            jobs.push(buzz_db::push::BatchedMatch {
                event: stored,
                attempt: 1,
            });
        }
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs,
        };
        let context = load_match_context(&state, &batch)
            .await
            .expect("match context");
        // The Home lease read is cross-scope: it must return every author's
        // lease, not only one user's, or a job completes with no wake.
        let mut lease_authors: Vec<Vec<u8>> = context
            .leases
            .iter()
            .map(|lease| lease.author.clone())
            .collect();
        lease_authors.sort_unstable();
        let mut expected_authors = vec![owner_bytes.clone(), agent_bytes.clone()];
        expected_authors.sort_unstable();
        assert_eq!(
            lease_authors, expected_authors,
            "the matcher loads both authors' leases"
        );
        let woken: Vec<Vec<Vec<u8>>> = batch
            .jobs
            .iter()
            .map(|job| {
                match_job(job, &context)
                    .expect("match")
                    .into_iter()
                    .map(|wake| wake.author)
                    .collect()
            })
            .collect();
        assert_eq!(
            woken,
            vec![vec![agent_bytes], vec![], vec![owner_bytes]],
            "agent mention wakes the agent; no mention wakes no one; owner mention wakes the owner"
        );

        // A `#p` history read joins the mention index, which must agree with
        // live matching: only the message that mentions the owner is theirs.
        let owner_mentions = state
            .db
            .query_events(
                Scope::Community(community),
                &buzz_db::EventQuery {
                    kinds: Some(vec![9]),
                    p_tag_hex: Some(owner.public_key().to_hex()),
                    ..buzz_db::EventQuery::for_community(community)
                },
            )
            .await
            .expect("query owner mentions");
        assert_eq!(
            owner_mentions
                .iter()
                .map(|stored| stored.event.id)
                .collect::<Vec<_>>(),
            vec![batch.jobs[2].event.event.id],
            "the mention index skips the owner attribution"
        );
    }

    /// The matcher on real channel rows: a member's lease that names no
    /// channel wakes for an ordinary channel's message but not for a system
    /// channel's. A member's lease that names the system channel by `#h`
    /// wakes for that channel only. A non-member's lease wakes for neither.
    /// Mutations: let system channel events reach a lease that does not name
    /// them → RED (the outsider or the broad lease wakes); never push system
    /// channels → RED (the named lease does not wake).
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn system_channel_messages_wake_only_named_member_leases() {
        use crate::handlers::group_state_postgres_tests::{create_channel, http_auth};
        use crate::handlers::ingest::ingest_event;

        let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let host = format!("push-system-{}.local", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let member = nostr::Keys::generate();
        let outsider = nostr::Keys::generate();

        let ordinary = create_channel(&state, &tenant, &member, &[]).await;
        let system = create_channel(&state, &tenant, &member, &[&["channel_type", "system"]]).await;

        let unnamed = serde_json::json!([{"filter": {"kinds": [9]}, "class": "default"}]);
        let named = serde_json::json!([{
            "filter": {"kinds": [9], "#h": [system.to_string()]},
            "class": "default"
        }]);
        let leases = [
            (&member, "unnamed", &unnamed),
            (&member, "named", &named),
            (&outsider, "unnamed", &unnamed),
        ];
        for (n, (keys, install, subscriptions)) in leases.into_iter().enumerate() {
            let source = [n as u8 + 1; 32];
            assert_eq!(
                buzz_db::push::replace_active_lease(
                    state.db.pool(),
                    community,
                    &keys.public_key().to_bytes(),
                    install,
                    buzz_db::push::LeaseVersion {
                        source_event_id: &source,
                        source_created_at: 10,
                        generation: 1,
                        expires_at: i64::MAX / 2,
                    },
                    buzz_db::push::ActiveLease {
                        endpoint_hash: &[n as u8 + 42; 32],
                        endpoint_grant: "opaque-grant",
                        max_class: "default",
                        subscriptions,
                    },
                )
                .await
                .expect("activate lease"),
                buzz_db::push::ReplaceLeaseOutcome::Accepted
            );
        }

        let mut jobs = Vec::new();
        for channel in [ordinary, system] {
            let event = EventBuilder::new(Kind::Custom(9), "hello")
                .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
                .sign_with_keys(&member)
                .unwrap();
            let id = event.id;
            ingest_event(&state, &tenant, event, http_auth(&member))
                .await
                .expect("ingest message");
            let stored = state
                .db
                .get_event_by_id(Scope::Community(community), id.as_bytes())
                .await
                .expect("load message")
                .expect("stored message");
            assert_eq!(stored.channel_id, Some(channel));
            jobs.push(buzz_db::push::BatchedMatch {
                event: stored,
                attempt: 1,
            });
        }
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs,
        };

        let context = load_match_context(&state, &batch)
            .await
            .expect("match context");
        let woken: Vec<Vec<(Vec<u8>, String)>> = batch
            .jobs
            .iter()
            .map(|job| {
                match_job(job, &context)
                    .expect("match")
                    .into_iter()
                    .map(|wake| (wake.author, wake.installation_id))
                    .collect()
            })
            .collect();
        let member_key = member.public_key().to_bytes().to_vec();
        assert_eq!(
            woken,
            vec![
                vec![(member_key.clone(), "unnamed".to_owned())],
                vec![(member_key, "named".to_owned())],
            ],
            "ordinary channel wakes its member's broad lease; system channel wakes only the lease that names it"
        );
    }

    /// Real channel rows: a message that mentions a non-member wakes their
    /// lease only in a listed channel, and does not add them. Send-time
    /// revalidation applies the same rule, so a channel that turns private
    /// after matching stops the wake.
    /// Mutations: drop the listed check at match or delivery → RED (private,
    /// unlisted or system mentions wake, or the flip still delivers); drop
    /// the mention check at delivery → RED (the plain message delivers).
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn nonmember_mentions_wake_only_in_listed_channels() {
        use crate::handlers::group_state_postgres_tests::{create_channel, http_auth};
        use crate::handlers::ingest::ingest_event;

        let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let host = format!("push-nonmember-{}.local", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let owner = nostr::Keys::generate();
        let outsider = nostr::Keys::generate();
        let outsider_bytes = outsider.public_key().to_bytes().to_vec();
        let me = outsider.public_key().to_hex();

        let open = create_channel(&state, &tenant, &owner, &[]).await;
        let private = create_channel(&state, &tenant, &owner, &[&["visibility", "private"]]).await;
        let unlisted = create_channel(&state, &tenant, &owner, &[&["unlisted", "true"]]).await;
        let system = create_channel(
            &state,
            &tenant,
            &owner,
            &[&["channel_type", "system"], &["visibility", "open"]],
        )
        .await;
        for channel in [open, unlisted, system] {
            let record = state
                .db
                .get_channel(Scope::Channel(community, channel))
                .await
                .expect("channel");
            assert_eq!(record.visibility, "open", "{channel}");
        }

        // Mobile's lease: wake on my `p`, ignore what I authored.
        let subscriptions = serde_json::json!([{
            "filter": {"kinds": [9], "#p": [me]},
            "class": "default",
            "ignore": [{"kinds": [9], "authors": [me]}],
        }]);
        assert_eq!(
            buzz_db::push::replace_active_lease(
                state.db.pool(),
                community,
                &outsider.public_key().to_bytes(),
                "phone",
                buzz_db::push::LeaseVersion {
                    source_event_id: &[1; 32],
                    source_created_at: 10,
                    generation: 1,
                    expires_at: i64::MAX / 2,
                },
                buzz_db::push::ActiveLease {
                    endpoint_hash: &[42; 32],
                    endpoint_grant: "opaque-grant",
                    max_class: "default",
                    subscriptions: &subscriptions,
                },
            )
            .await
            .expect("activate lease"),
            buzz_db::push::ReplaceLeaseOutcome::Accepted
        );

        let mut jobs = Vec::new();
        for (channel, mention) in [
            (open, true),
            (open, false),
            (private, true),
            (unlisted, true),
            (system, true),
        ] {
            let mut event = EventBuilder::new(Kind::Custom(9), "hello")
                .tag(Tag::parse(["h", &channel.to_string()]).unwrap());
            if mention {
                event = event.tag(Tag::public_key(outsider.public_key()));
            }
            let event = event.sign_with_keys(&owner).unwrap();
            let id = event.id;
            ingest_event(&state, &tenant, event, http_auth(&owner))
                .await
                .expect("ingest message");
            let stored = state
                .db
                .get_event_by_id(Scope::Community(community), id.as_bytes())
                .await
                .expect("load message")
                .expect("stored message");
            assert_eq!(stored.channel_id, Some(channel));
            jobs.push(buzz_db::push::BatchedMatch {
                event: stored,
                attempt: 1,
            });
        }
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs,
        };
        let context = load_match_context(&state, &batch)
            .await
            .expect("match context");
        let woken: Vec<usize> = batch
            .jobs
            .iter()
            .map(|job| match_job(job, &context).expect("match").len())
            .collect();
        assert_eq!(
            woken,
            vec![1, 0, 0, 0, 0],
            "only the mention in the listed channel wakes the non-member"
        );
        assert!(
            !state
                .db
                .is_member(Scope::Channel(community, open), &outsider_bytes)
                .await
                .expect("membership"),
            "a mention does not add the non-member"
        );

        let wake = |job: &buzz_db::push::BatchedMatch| buzz_db::push::ClaimedWake {
            community,
            id: uuid::Uuid::new_v4(),
            claim_id: uuid::Uuid::new_v4(),
            event_id: job.event.event.id.as_bytes().to_vec(),
            channel_id: job.event.channel_id,
            author: outsider_bytes.clone(),
            installation_id: "phone".into(),
            lease_generation: 1,
            endpoint_grant: "opaque-grant".into(),
            class: "default".into(),
            expires_at: i64::MAX / 2,
            queued_at: chrono::Utc::now(),
            attempt: 1,
        };
        let authorizes = |index: usize, channel: uuid::Uuid| {
            let wake = wake(&batch.jobs[index]);
            let state = &state;
            async move {
                channel_authorizes_wake(state, &wake, channel)
                    .await
                    .expect("revalidate")
            }
        };
        assert!(authorizes(0, open).await, "mention in a listed channel");
        assert!(!authorizes(1, open).await, "plain message");
        assert!(!authorizes(2, private).await, "private channel");
        assert!(!authorizes(3, unlisted).await, "unlisted channel");
        assert!(!authorizes(4, system).await, "system channel");

        let flip = EventBuilder::new(Kind::Custom(9002), "")
            .tags([
                Tag::parse(["h", &open.to_string()]).unwrap(),
                Tag::parse(["visibility", "private"]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap();
        let flipped = ingest_event(&state, &tenant, flip, http_auth(&owner))
            .await
            .expect("make private");
        assert!(flipped.accepted, "{}", flipped.message);
        assert!(
            !authorizes(0, open).await,
            "a channel that turned private stops the wake"
        );
    }

    /// Real rows, a group of thousands: matching looks up only the lease
    /// holders in the group (never its roster) and counts the other members
    /// no further than `p_tags_max` + 1, so a large group mention is
    /// suppressed by a lease's `p_tags_max` while a direct mention is not.
    /// The count is distinct across groups and leaves out the author and
    /// `p`-tagged members.
    /// Mutations: load the whole roster into the context, drop the cap or
    /// the per-group limit, or drop the exclusions or DISTINCT from
    /// `count_members_among` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_large_group_is_matched_through_bounded_reads() {
        use crate::handlers::group_state_postgres_tests::{
            create_channel, edit_channel, make_group,
        };

        let base = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let mut state = (*base).clone();
        let mut config = (*state.config).clone();
        config.mentionable_groups = true;
        state.config = std::sync::Arc::new(config);
        let on = std::sync::Arc::new(state);
        let host = format!("push-large-group-{}.local", uuid::Uuid::new_v4().simple());
        let community = on
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let owner = nostr::Keys::generate();
        let reader = nostr::Keys::generate();
        let me = reader.public_key().to_hex();
        let open = create_channel(&on, &tenant, &owner, &[]).await;
        let team = make_group(&on, &tenant, &owner, &[&reader]).await;
        let crew = make_group(&on, &tenant, &owner, &[&reader]).await;
        for group in [team, crew] {
            edit_channel(&on, &tenant, &owner, group, &[&["mentionable", "true"]])
                .await
                .expect("mentionable");
        }
        // 3,000 more members in team; crew's are the first 100 of them.
        for (group, n) in [(team, 3_000), (crew, 100)] {
            sqlx::query(
                "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
                 SELECT $1, $2, sha256(convert_to('large-' || i::text || $3::text, 'UTF8')), 'member' \
                 FROM generate_series(1, $4) AS i",
            )
            .bind(community.as_uuid())
            .bind(group)
            .bind(team.to_string())
            .bind(n)
            .execute(on.db.pool())
            .await
            .expect("members");
        }

        // The count: distinct across groups, without the excluded keys.
        let owner_bytes = owner.public_key().to_bytes().to_vec();
        let reader_bytes = reader.public_key().to_bytes().to_vec();
        let count = |groups: Vec<uuid::Uuid>, excluded: Vec<Vec<u8>>, cap: i64| {
            let on = on.clone();
            async move {
                on.db
                    .count_members_among(Scope::Channels(community, groups), &excluded, cap)
                    .await
                    .expect("count")
            }
        };
        // Owner, reader and 3,000.
        assert_eq!(count(vec![team, crew], vec![], 10_000).await, 3_002);
        assert_eq!(
            count(
                vec![team, crew],
                vec![owner_bytes.clone(), reader_bytes.clone()],
                10_000
            )
            .await,
            3_000
        );
        assert_eq!(count(vec![team], vec![], 11).await, 11, "capped");
        assert_eq!(
            count(vec![team, crew], vec![], 11).await,
            11,
            "capped across groups"
        );
        // The plan: each group's members are read in key order and stop at
        // the cap, so no scan of channel_members returns more than 11 rows,
        // with two groups as with one.
        // A constant statement behind a constant prefix: nothing untrusted.
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) {}",
            buzz_db::channel_members::COUNT_MEMBERS_AMONG_SQL
        )))
        .bind(community.as_uuid())
        .bind(vec![team, crew])
        .bind(Vec::<Vec<u8>>::new())
        .bind(11_i64)
        .fetch_all(on.db.pool())
        .await
        .expect("explain");
        let scans: Vec<&String> = plan
            .iter()
            .filter(|line| line.contains("on channel_members"))
            .collect();
        assert!(!scans.is_empty(), "{plan:#?}");
        for scan in scans {
            let rows: u64 = scan
                .split("rows=")
                .nth(1)
                .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|n| n.parse().ok())
                .unwrap_or_else(|| panic!("{plan:#?}"));
            assert!(rows <= 11, "a roster scan read {rows} rows: {plan:#?}");
        }

        let subscriptions = serde_json::json!([{
            "filter": {"kinds": [9], "#p": [me]},
            "class": "default",
            "suppress": {"p_tags_max": 10},
        }]);
        assert_eq!(
            buzz_db::push::replace_active_lease(
                on.db.pool(),
                community,
                &reader.public_key().to_bytes(),
                "phone",
                buzz_db::push::LeaseVersion {
                    source_event_id: &[3; 32],
                    source_created_at: 10,
                    generation: 1,
                    expires_at: i64::MAX / 2,
                },
                buzz_db::push::ActiveLease {
                    endpoint_hash: &[44; 32],
                    endpoint_grant: "opaque-grant",
                    max_class: "default",
                    subscriptions: &subscriptions,
                },
            )
            .await
            .expect("activate lease"),
            buzz_db::push::ReplaceLeaseOutcome::Accepted
        );
        let job = |tag: [&str; 2]| {
            let event = EventBuilder::new(Kind::Custom(9), "hi")
                .tag(Tag::parse(["h", &open.to_string()]).unwrap())
                .tag(Tag::parse(tag).unwrap())
                .sign_with_keys(&owner)
                .unwrap();
            buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event, Some(open)),
                attempt: 1,
            }
        };
        let team_id = team.to_string();
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs: vec![job(["g", &team_id]), job(["p", &me])],
        };
        let context = load_match_context(&on, &batch).await.expect("context");
        assert_eq!(
            context.group_members.get(&team),
            Some(&vec![me.clone()]),
            "only the lease holder is looked up"
        );
        assert_eq!(
            context.group_counts.get(&batch.jobs[0].event.event.id),
            Some(&11),
            "counted no further than p_tags_max + 1"
        );
        let woken: Vec<usize> = batch
            .jobs
            .iter()
            .map(|job| match_job(job, &context).expect("match").len())
            .collect();
        assert_eq!(
            woken,
            vec![0, 1],
            "the large group is suppressed, the direct mention is not"
        );
    }

    /// Real rows: a message in a listed channel that tags a mentionable
    /// group with `g` wakes a group member who is not in the channel, and
    /// send-time revalidation lets it through only while they are still in
    /// the group. With the relay's switch off, or for a group that is not
    /// mentionable, the `g` wakes nobody.
    /// The sender is never mentioned by their own group mention, and a
    /// channel member's wake survives their leaving the group.
    /// Mutations: drop the group expansion at match, the group check at
    /// delivery, the sender check in `group_mentions_reader`, or the switch
    /// check in `mentionable_groups` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn group_mentions_wake_current_group_members() {
        use crate::handlers::group_state_postgres_tests::{
            create_channel, edit_channel, http_auth, make_group,
        };
        use crate::handlers::ingest::ingest_event;

        let base = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let with_switch = |on: bool| {
            let mut state = (*base).clone();
            let mut config = (*state.config).clone();
            config.mentionable_groups = on;
            state.config = std::sync::Arc::new(config);
            std::sync::Arc::new(state)
        };
        let (on, off) = (with_switch(true), with_switch(false));
        let host = format!("push-group-{}.local", uuid::Uuid::new_v4().simple());
        let community = on
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let owner = nostr::Keys::generate();
        let reader = nostr::Keys::generate();
        let reader_bytes = reader.public_key().to_bytes().to_vec();
        let me = reader.public_key().to_hex();

        let open = create_channel(&on, &tenant, &owner, &[]).await;
        let team = make_group(&on, &tenant, &owner, &[&reader]).await;
        edit_channel(&on, &tenant, &owner, team, &[&["mentionable", "true"]])
            .await
            .expect("mentionable");
        let quiet = make_group(&on, &tenant, &owner, &[&reader]).await;

        let subscriptions = serde_json::json!([{
            "filter": {"kinds": [9], "#p": [me]},
            "class": "default",
        }]);
        assert_eq!(
            buzz_db::push::replace_active_lease(
                on.db.pool(),
                community,
                &reader.public_key().to_bytes(),
                "phone",
                buzz_db::push::LeaseVersion {
                    source_event_id: &[2; 32],
                    source_created_at: 10,
                    generation: 1,
                    expires_at: i64::MAX / 2,
                },
                buzz_db::push::ActiveLease {
                    endpoint_hash: &[43; 32],
                    endpoint_grant: "opaque-grant",
                    max_class: "default",
                    subscriptions: &subscriptions,
                },
            )
            .await
            .expect("activate lease"),
            buzz_db::push::ReplaceLeaseOutcome::Accepted
        );

        let mut jobs = Vec::new();
        for group in [team, quiet] {
            let event = EventBuilder::new(Kind::Custom(9), "hi @team")
                .tag(Tag::parse(["h", &open.to_string()]).unwrap())
                .tag(Tag::parse(["g", &group.to_string()]).unwrap())
                .sign_with_keys(&owner)
                .unwrap();
            let id = event.id;
            // Stored with the switch off, so the unmentionable group's `g`
            // is accepted as inert.
            let stored = ingest_event(&off, &tenant, event, http_auth(&owner))
                .await
                .expect("ingest message");
            assert!(stored.accepted, "{}", stored.message);
            jobs.push(buzz_db::push::BatchedMatch {
                event: on
                    .db
                    .get_event_by_id(Scope::Community(community), id.as_bytes())
                    .await
                    .expect("load message")
                    .expect("stored message"),
                attempt: 1,
            });
        }
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs,
        };
        async fn woken(
            state: &crate::state::AppState,
            batch: &buzz_db::push::ClaimedMatchBatch,
        ) -> Vec<usize> {
            let context = load_match_context(state, batch)
                .await
                .expect("match context");
            batch
                .jobs
                .iter()
                .map(|job| match_job(job, &context).expect("match").len())
                .collect()
        }
        assert_eq!(
            woken(&on, &batch).await,
            vec![1, 0],
            "only the mentionable group wakes"
        );
        assert_eq!(
            woken(&off, &batch).await,
            vec![0, 0],
            "switch off wakes nobody"
        );

        let wake = buzz_db::push::ClaimedWake {
            community,
            id: uuid::Uuid::new_v4(),
            claim_id: uuid::Uuid::new_v4(),
            event_id: batch.jobs[0].event.event.id.as_bytes().to_vec(),
            channel_id: Some(open),
            author: reader_bytes.clone(),
            installation_id: "phone".into(),
            lease_generation: 1,
            endpoint_grant: "opaque-grant".into(),
            class: "default".into(),
            expires_at: i64::MAX / 2,
            queued_at: chrono::Utc::now(),
            attempt: 1,
        };
        assert!(
            channel_authorizes_wake(&on, &wake, open)
                .await
                .expect("revalidate"),
            "a group member is mentioned"
        );
        assert!(
            !channel_authorizes_wake(&off, &wake, open)
                .await
                .expect("revalidate"),
            "switch off at delivery"
        );
        // The group mentions its members, never its sender, who is one too.
        let owner_bytes = owner.public_key().to_bytes().to_vec();
        assert!(
            super::group_mentions_reader(&on, community, &batch.jobs[0].event, &reader_bytes)
                .await
                .expect("reader")
        );
        assert!(
            !super::group_mentions_reader(&on, community, &batch.jobs[0].event, &owner_bytes)
                .await
                .expect("sender"),
            "the sender is not mentioned by their own group mention"
        );
        let remove = EventBuilder::new(Kind::Custom(9001), "")
            .tags([
                Tag::parse(["h", &team.to_string()]).unwrap(),
                Tag::parse(["p", &me]).unwrap(),
            ])
            .sign_with_keys(&owner)
            .unwrap();
        let removed = ingest_event(&on, &tenant, remove, http_auth(&owner))
            .await
            .expect("remove from group");
        assert!(removed.accepted, "{}", removed.message);
        assert!(
            !channel_authorizes_wake(&on, &wake, open)
                .await
                .expect("revalidate"),
            "removed from the group before delivery"
        );
        // A channel member's wake is still delivered after they leave the
        // group: they can read the channel either way.
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, 'member')",
        )
        .bind(community.as_uuid())
        .bind(open)
        .bind(&reader_bytes)
        .execute(on.db.pool())
        .await
        .expect("join channel");
        assert!(
            channel_authorizes_wake(&on, &wake, open)
                .await
                .expect("revalidate"),
            "a channel member removed from the group is still woken"
        );
    }
}
