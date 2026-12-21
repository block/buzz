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
/// its listed channels, where a mention reaches a non-member. The members of
/// the groups the jobs tag are not part of it: they are read afterward, only
/// for jobs that some opted-in lease waits on (see [`process_match_batch`]).
struct MatchContext {
    leases: Vec<buzz_db::push::MatchLease>,
    memberships: std::collections::HashSet<(uuid::Uuid, Vec<u8>)>,
    named_only: NamedOnlyChannels,
    listed: std::collections::HashSet<uuid::Uuid>,
    /// The relay's `mentionable_groups` switch. Off, no lease waits on a group.
    groups_enabled: bool,
}

use buzz_db::channel_members::MENTIONABLE_GROUP_READ_CAP;

/// The members (hex) of a group at the moment the relay received a message,
/// keyed by the group and that moment in microseconds. A group recipient is a
/// member whose current membership began no later than the relay received the
/// message, so a match that runs late never wakes someone who joined in the
/// meantime.
type GroupMembers = HashMap<(uuid::Uuid, i64), Vec<String>>;

/// How long a batch's group member read may take: connection checkout and
/// statement, which the database also stops.
const GROUP_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

/// Test hook: a community listed here has its group member reads held until
/// the gate is notified, then failed, so a test can observe what the matcher
/// does while a read is outstanding, and when one fails.
#[cfg(test)]
static GROUP_READ_GATES: std::sync::Mutex<
    Option<HashMap<buzz_core::CommunityId, Arc<tokio::sync::Notify>>>,
> = std::sync::Mutex::new(None);

/// The members of the mentionable groups `jobs` tag, at most
/// [`MENTIONABLE_GROUP_READ_CAP`] per group, with each group's eligibility in
/// the same statement. One read serves the whole batch, within
/// [`GROUP_READ_DEADLINE`]; the matcher is a single serial loop, so no other
/// group read runs beside it on this pod.
async fn group_members_for_jobs(
    state: &AppState,
    community: buzz_core::CommunityId,
    jobs: &[&buzz_db::push::BatchedMatch],
) -> anyhow::Result<GroupMembers> {
    #[cfg(test)]
    {
        let gate = GROUP_READ_GATES.lock().ok().and_then(|gates| {
            gates
                .as_ref()
                .and_then(|gates| gates.get(&community).cloned())
        });
        if let Some(gate) = gate {
            gate.notified().await;
            anyhow::bail!("group read failed by test");
        }
    }
    let mut received: Vec<(uuid::Uuid, chrono::DateTime<chrono::Utc>)> = jobs
        .iter()
        .flat_map(|job| {
            crate::handlers::groups::mentioned_groups_lenient(&job.event)
                .into_iter()
                .map(|group| (group, job.event.received_at))
        })
        .collect();
    received.sort_unstable();
    received.dedup();
    let mut groups: Vec<uuid::Uuid> = received.iter().map(|(group, _)| *group).collect();
    groups.dedup();
    let mut members = GroupMembers::new();
    for (group, at, pubkey) in state
        .db
        .mentionable_group_members_capped(
            Scope::Channels(community, groups),
            &received,
            MENTIONABLE_GROUP_READ_CAP,
            GROUP_READ_DEADLINE,
        )
        .await?
    {
        members
            .entry((group, at.timestamp_micros()))
            .or_default()
            .push(hex::encode(pubkey));
    }
    Ok(members)
}

/// The people an event mentions as push sees it. Literal: its `p` tags, for
/// every subscription that did not opt into groups, exactly as before groups
/// existed. With groups: also every member of a mentionable group it tags
/// with `g`, as if the author had tagged them one by one (never the author
/// for a group).
///
/// Matching reads this set rather than a copy of the event with one `p` tag
/// per member, so `#p` filters and `p_tags_max` cost a set lookup each. A
/// group is read only up to [`MENTIONABLE_GROUP_READ_CAP`] members, which
/// suffices: a group subscription's `p_tags_max` is at most
/// [`crate::handlers::push_lease::GROUP_P_TAGS_MAX`], so a group that fills
/// the cap exceeds it even without the author, and `count` saturates.
struct Recipients<'a> {
    /// Every distinct mentioned pubkey (hex), group members included.
    readers: HashSet<&'a str>,
    /// The number `p_tags_max` compares: the event's own `p` tags plus each
    /// group member they did not name; `u64::MAX` once a group fills the cap.
    count: u64,
    /// Whether groups added anyone, so `#p` filters need the set.
    expanded: bool,
}

impl<'a> Recipients<'a> {
    /// The literal recipients: `p` tags only.
    fn literal(stored: &'a buzz_core::StoredEvent) -> Self {
        Self {
            readers: mentioned_readers(&stored.event),
            count: literal_p_count(&stored.event),
            expanded: false,
        }
    }

    /// The recipients with groups: `p` tags plus the members of each group in
    /// `group_members` the event tags.
    fn with_groups(
        stored: &'a buzz_core::StoredEvent,
        group_members: &'a GroupMembers,
        author: &'a str,
    ) -> Self {
        let mut recipients = Self::literal(stored);
        for group in crate::handlers::groups::mentioned_groups_lenient(stored) {
            let Some(members) = group_members.get(&(group, stored.received_at.timestamp_micros()))
            else {
                continue;
            };
            if members.len() as i64 >= MENTIONABLE_GROUP_READ_CAP {
                recipients.count = u64::MAX;
            }
            for member in members {
                // Writing to a group does not mention its author.
                if member != author && recipients.readers.insert(member.as_str()) {
                    recipients.count = recipients.count.saturating_add(1);
                    recipients.expanded = true;
                }
            }
        }
        recipients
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
    Ok(MatchContext {
        leases,
        memberships,
        named_only,
        listed,
        groups_enabled: state.config.mentionable_groups,
    })
}

/// Match one claimed batch in two stages, so an ordinary alert never waits on
/// a group read:
///
/// 1. The ordinary pass matches every lease that does not wait on a group
///    mention, on literal `p` tags, and enqueues those wakes.
/// 2. Only then, and only for jobs that some opted-in lease waits on (a `g`
///    tag push reads, and a lease that opted in and could be woken by it),
///    the group pass reads the groups' members once for the batch, within
///    [`GROUP_READ_DEADLINE`], and matches those leases.
///
/// If the group read fails, the job is retried for the group pass alone: the
/// retry records that its ordinary pass is done, even if it matched nothing,
/// and does not run it again. On the job's last attempt the opted-in leases
/// are matched on literal `p` tags instead, so a direct mention is never lost
/// to a group read that keeps failing.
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
                    false,
                )
                .await
            {
                warn!(%community, "push match batch retry failed: {e}");
            }
            return;
        }
    };
    let id_of = |job: &buzz_db::push::BatchedMatch| job.event.event.id.as_bytes().to_vec();
    let last_attempt =
        |job: &buzz_db::push::BatchedMatch| job.attempt >= buzz_db::push::MAX_MATCH_ATTEMPTS;
    let mut completed = Vec::new();
    // Retried with the ordinary pass not (or not known to be) done, and
    // retried for the group pass alone.
    let mut retry = Vec::new();
    let mut retry_group = Vec::new();
    // Jobs whose ordinary pass is done, with whether it owes wakes.
    let mut passed: Vec<(&buzz_db::push::BatchedMatch, bool)> = Vec::new();
    let mut wakes: Vec<buzz_db::push::WakeRequest> = Vec::new();
    for job in &batch.jobs {
        let match_queue_seconds = Utc::now()
            .signed_duration_since(job.event.received_at)
            .num_milliseconds()
            .max(0) as f64
            / 1_000.0;
        metrics::histogram!("buzz_push_match_queue_seconds").record(match_queue_seconds);
        if job.ordinary_done {
            passed.push((job, false));
            continue;
        }
        match match_job(job, &context, Pass::Ordinary) {
            Ok(owed) => {
                passed.push((job, !owed.is_empty()));
                wakes.extend(owed);
            }
            Err(e) => {
                metrics::counter!("buzz_push_match_jobs_total", "result" => "error").increment(1);
                warn!(event_id=%job.event.event.id, attempt=job.attempt, "push match failed: {e}");
                if last_attempt(job) {
                    // A poison event/lease must not retry forever or pin
                    // delivered outbox retention through the rematch guard.
                    completed.push(id_of(job));
                } else {
                    retry.push(id_of(job));
                }
            }
        }
    }
    // One transaction for every ordinary wake in the batch (T2b). Only a
    // failed enqueue sends the contributing jobs back for an idempotent
    // rematch (the outbox dedup key absorbs any wakes that did commit).
    let ordinary_ok = enqueue_wakes(state, community, &wakes).await;
    let mut group_jobs: Vec<(&buzz_db::push::BatchedMatch, bool)> = Vec::new();
    for (job, matched) in passed {
        if matched && !ordinary_ok {
            if last_attempt(job) {
                completed.push(id_of(job));
            } else {
                retry.push(id_of(job));
            }
        } else if needs_group_pass(job, &context) {
            group_jobs.push((job, matched));
        } else {
            let result = if matched { "matched" } else { "unmatched" };
            metrics::counter!("buzz_push_match_jobs_total", "result" => result).increment(1);
            completed.push(id_of(job));
        }
    }
    if !group_jobs.is_empty() {
        // A failed or slow read holds back only these jobs, and its deadline
        // bounds how long this matcher spends on it.
        let read: Vec<&buzz_db::push::BatchedMatch> =
            group_jobs.iter().map(|(job, _)| *job).collect();
        let members = match group_members_for_jobs(state, community, &read).await {
            Ok(members) => Some(members),
            Err(e) => {
                warn!(%community, "push group member read failed: {e}");
                None
            }
        };
        let mut group_wakes = Vec::new();
        let mut owing = Vec::new();
        for (job, matched) in group_jobs {
            let pass = match &members {
                Some(members) => Pass::Group(Some(members)),
                None if last_attempt(job) => Pass::Group(None),
                None => {
                    metrics::counter!("buzz_push_match_jobs_total", "result" => "group_deferred")
                        .increment(1);
                    retry_group.push(id_of(job));
                    continue;
                }
            };
            match match_job(job, &context, pass) {
                Ok(owed) => {
                    let result = if matched || !owed.is_empty() {
                        "matched"
                    } else {
                        "unmatched"
                    };
                    metrics::counter!("buzz_push_match_jobs_total", "result" => result)
                        .increment(1);
                    owing.push((job, !owed.is_empty()));
                    group_wakes.extend(owed);
                }
                Err(e) => {
                    metrics::counter!("buzz_push_match_jobs_total", "result" => "error")
                        .increment(1);
                    warn!(event_id=%job.event.event.id, attempt=job.attempt, "push match failed: {e}");
                    if last_attempt(job) {
                        completed.push(id_of(job));
                    } else {
                        retry_group.push(id_of(job));
                    }
                }
            }
        }
        let group_ok = enqueue_wakes(state, community, &group_wakes).await;
        for (job, owed) in owing {
            if owed && !group_ok && !last_attempt(job) {
                retry_group.push(id_of(job));
            } else {
                completed.push(id_of(job));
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
    for (ids, ordinary_done) in [(&retry, false), (&retry_group, true)] {
        if let Err(e) = state
            .db
            .retry_push_match_batch(
                Scope::Community(community),
                batch.claim_id,
                ids,
                Utc::now() + TimeDelta::seconds(2),
                ordinary_done,
            )
            .await
        {
            warn!(%community, "push match batch retry failed: {e}");
        }
    }
}

/// Enqueue `wakes` in one transaction. InactiveLease and Duplicate outcomes
/// are per-request non-errors; `false` means the transaction failed.
async fn enqueue_wakes(
    state: &AppState,
    community: buzz_core::CommunityId,
    wakes: &[buzz_db::push::WakeRequest],
) -> bool {
    if wakes.is_empty() {
        return true;
    }
    match state
        .db
        .enqueue_push_wakes(Scope::Community(community), wakes)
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
            true
        }
        Err(e) => {
            metrics::counter!("buzz_push_wake_enqueue_errors_total").increment(1);
            warn!(%community, "push wake batch enqueue failed: {e}");
            false
        }
    }
}

/// Which leases a matching pass reads, and as whom they see the mentions.
#[derive(Clone, Copy)]
enum Pass<'a> {
    /// Every lease that does not wait on a group, on literal `p` tags.
    Ordinary,
    /// The leases that wait on a group. With the members of the groups the
    /// job tags, each member counts as `p`-tagged; with `None` (the last
    /// attempt after a failed read), only literal `p` tags count.
    Group(Option<&'a GroupMembers>),
}

/// Whether the job's channel is listed, where a mention reaches a non-member.
fn job_listed(job: &buzz_db::push::BatchedMatch, context: &MatchContext) -> bool {
    job.event
        .channel_id
        .is_some_and(|channel| context.listed.contains(&channel))
}

/// Whether the lease author is in the job's channel; any author is for an
/// event with no channel.
fn job_member(
    job: &buzz_db::push::BatchedMatch,
    context: &MatchContext,
    lease: &buzz_db::push::MatchLease,
) -> bool {
    job.event.channel_id.is_none_or(|channel| {
        context
            .memberships
            .contains(&(channel, lease.author.clone()))
    })
}

/// Whether `lease` waits on the group read for a job: the relay's switch is
/// on, the job tags a group push reads (`tags_groups`), the lease opted in,
/// and a group could wake its author: they are in the channel, or it is
/// listed. An opted-in outsider in a DM or private channel waits for nothing.
fn waits_on_group(
    job: &buzz_db::push::BatchedMatch,
    context: &MatchContext,
    lease: &buzz_db::push::MatchLease,
    tags_groups: bool,
    listed: bool,
) -> bool {
    context.groups_enabled
        && tags_groups
        && lease.groups
        && (listed || job_member(job, context, lease))
}

/// Whether some authorized lease waits on the group read for `job`. When none
/// does, the batch skips the read for it.
fn needs_group_pass(job: &buzz_db::push::BatchedMatch, context: &MatchContext) -> bool {
    let tags_groups = !crate::handlers::groups::mentioned_groups_lenient(&job.event).is_empty();
    let listed = job_listed(job, context);
    context.leases.iter().any(|lease| {
        waits_on_group(job, context, lease, tags_groups, listed)
            && reader_authorized_for_event(&job.event.event, &hex::encode(&lease.author))
    })
}

/// Pure match evaluation of one pass: no DB access. Returns the wake requests
/// this job owes for the leases `pass` reads, which the caller flushes
/// set-wise for the whole batch.
fn match_job(
    job: &buzz_db::push::BatchedMatch,
    context: &MatchContext,
    pass: Pass<'_>,
) -> anyhow::Result<Vec<buzz_db::push::WakeRequest>> {
    let mut wakes = Vec::new();
    // A subscription that opted into groups reads the members of the
    // mentionable groups the event tags as `p`-tagged for every mention
    // rule below: `#p` filters, ignore filters, the non-member exception and
    // `p_tags_max`. Every other subscription reads only literal `p` tags.
    // Authorization still reads the event as sent. Both sets are built once
    // per event, not per lease or subscription.
    let event_author = job.event.event.pubkey.to_hex();
    let literal = Recipients::literal(&job.event);
    let tags_groups = !crate::handlers::groups::mentioned_groups_lenient(&job.event).is_empty();
    let grouped = match pass {
        Pass::Group(Some(members)) => {
            Some(Recipients::with_groups(&job.event, members, &event_author))
        }
        _ => None,
    };
    let listed = job_listed(job, context);
    for lease in &context.leases {
        let author_hex = hex::encode(&lease.author);
        if !reader_authorized_for_event(&job.event.event, &author_hex) {
            continue;
        }
        // The two passes split the leases between them: a lease belongs to
        // exactly one.
        let waits = waits_on_group(job, context, lease, tags_groups, listed);
        if waits != matches!(pass, Pass::Group(_)) {
            continue;
        }
        let member = job_member(job, context, lease);
        let recipients = grouped.as_ref().unwrap_or(&literal);
        // A non-member is woken only in a listed channel, and only when
        // mentioned: decided before the lease's subscriptions are parsed.
        if !member && !(listed && recipients.readers.contains(author_hex.as_str())) {
            continue;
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

/// What a batch owes `job` when nothing fails: the ordinary pass, then,
/// when some lease waits on a group, the group pass reading `members`.
#[cfg(test)]
fn match_both(
    job: &buzz_db::push::BatchedMatch,
    context: &MatchContext,
    members: &GroupMembers,
) -> anyhow::Result<Vec<buzz_db::push::WakeRequest>> {
    let mut wakes = match_job(job, context, Pass::Ordinary)?;
    if needs_group_pass(job, context) {
        wakes.extend(match_job(job, context, Pass::Group(Some(members)))?);
    }
    Ok(wakes)
}

/// How many `p` tags `event` carries, duplicates included and workflow
/// owner attribution not, as `p_tags_max` has always counted them.
fn literal_p_count(event: &nostr::Event) -> u64 {
    event
        .tags
        .iter()
        .filter(|t| {
            t.as_slice().first().is_some_and(|name| name == "p")
                && !is_workflow_owner_attribution(event, t)
        })
        .count() as u64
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
/// member, or the channel is still listed and the event mentions them: by
/// `p`, or, for a lease that opted into groups, by a `g` tag naming a group
/// they were in when the relay received the event (one bounded read, only on
/// this path). The `g` path never admits anyone the matcher would not have
/// woken through a group, so it is no wider than `p`: a channel member who
/// matched through a broad filter and then left is not let through by a `g`
/// tag for a group they were never in. Someone removed from a group in the
/// seconds before delivery still counts as a member when it arrived.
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
    Ok(mentions_reader(&stored.event, &author_hex)
        || (wake.lease_groups && was_in_tagged_group(state, wake, &stored).await?))
}

/// Whether the wake's recipient, never the event's author, was a member of a
/// group `stored` tags with a `g` tag push reads (an admitted kind, a
/// canonical group id, at most 32) when the relay received it. No read
/// happens while the relay's switch is off or the event tags no group.
async fn was_in_tagged_group(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
    stored: &buzz_core::StoredEvent,
) -> buzz_db::Result<bool> {
    if !state.config.mentionable_groups
        || stored.event.pubkey.to_bytes().as_slice() == wake.author.as_slice()
    {
        return Ok(false);
    }
    let groups = crate::handlers::groups::mentioned_groups_lenient(stored);
    if groups.is_empty() {
        return Ok(false);
    }
    state
        .db
        .member_of_any_at(
            Scope::Channels(wake.community, groups),
            &wake.author,
            stored.received_at,
        )
        .await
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

    /// [`match_both`] where no group has members.
    fn match_plain(
        job: &buzz_db::push::BatchedMatch,
        context: &MatchContext,
    ) -> anyhow::Result<Vec<buzz_db::push::WakeRequest>> {
        match_both(job, context, &GroupMembers::new())
    }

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
                groups: false,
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
            groups_enabled: true,
        };
        let job = |channel: Option<uuid::Uuid>| {
            let mut event = EventBuilder::new(Kind::Custom(9), "hi");
            if let Some(channel) = channel {
                event = event.tag(Tag::parse(["h", &channel.to_string()]).unwrap());
            }
            buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event.sign_with_keys(&sender).unwrap(), channel),
                attempt: 1,
                ordinary_done: false,
            }
        };
        let wakes = |keys: &nostr::Keys, filter: Value, channel| {
            match_plain(&job(channel), &context(keys, filter))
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
                groups: false,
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
            groups_enabled: true,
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
                ordinary_done: false,
            };
            match_plain(&job, &context)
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
                groups_enabled: true,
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
                ordinary_done: false,
            };
            match_plain(&job, &context).unwrap().len()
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
                groups: false,
            }],
            memberships: Default::default(),
            named_only: NamedOnlyChannels::from_typed([(system, "system".to_owned())]),
            listed: [open].into_iter().collect(),
            groups_enabled: true,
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
                ordinary_done: false,
            };
            match_plain(&job, &context(filter)).unwrap().len()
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

    /// A group is matched as a set, never as one `p` tag per member: the
    /// count is the event's own `p` tags (duplicates kept) plus each member
    /// they did not name (not the author), a `#p` filter matches any member,
    /// and the rest of a filter with `#p` still applies to the event as sent.
    /// A group read to the cap may have more members, so its count saturates.
    /// The literal recipients never see the group.
    /// Mutations: count the author, count a member already `p`-tagged, drop
    /// the saturation, or drop the non-`p` part of a `#p` filter → RED.
    #[test]
    fn recipients_match_a_group_as_a_set() {
        let sender = nostr::Keys::generate();
        let author = sender.public_key().to_hex();
        let named = nostr::Keys::generate().public_key().to_hex();
        let group = uuid::Uuid::new_v4();
        let mut members: Vec<String> = (0..10)
            .map(|_| nostr::Keys::generate().public_key().to_hex())
            .collect();
        members.push(author.clone());
        members.push(named.clone());
        let last = members[9].clone();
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
        let at = stored.received_at.timestamp_micros();
        let group_members: GroupMembers = [((group, at), members.clone())].into_iter().collect();
        let recipients = Recipients::with_groups(&stored, &group_members, &author);
        // Two `p` tags as sent, plus 10 members; not the author, and not
        // `named` a second time.
        assert_eq!(recipients.count, 12);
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
        let literal = Recipients::literal(&stored);
        assert_eq!(literal.count, 2);
        assert!(!literal.filter_matches(
            &filter(serde_json::json!({"kinds": [9], "#p": [last]})),
            &stored
        ));

        // A group read to the cap may hold more: the count saturates.
        let mut full = members;
        while (full.len() as i64) < MENTIONABLE_GROUP_READ_CAP {
            full.push(nostr::Keys::generate().public_key().to_hex());
        }
        let group_members: GroupMembers = [((group, at), full)].into_iter().collect();
        assert_eq!(
            Recipients::with_groups(&stored, &group_members, &author).count,
            u64::MAX
        );
    }

    /// The two passes split the leases between them, so a group wake is
    /// never matched twice and an ordinary alert never needs the group read.
    /// A lease that opted in waits for the group pass only when the job tags
    /// a group, the relay's switch is on, and a group could wake its author
    /// (they are in the channel, or it is listed). The group pass without
    /// members, the last attempt's fallback after a failed read, matches
    /// literal `p` tags.
    /// Mutations: put opted-in leases in the ordinary pass, drop the channel
    /// check from `waits_on_group`, ignore the relay's switch, or let the
    /// fallback read group members → RED.
    #[test]
    fn the_passes_split_the_leases_and_the_fallback_matches_literal_p() {
        let (opted, legacy, outsider) = (
            nostr::Keys::generate(),
            nostr::Keys::generate(),
            nostr::Keys::generate(),
        );
        let channel = uuid::Uuid::new_v4();
        let lease = |keys: &nostr::Keys, groups: bool| buzz_db::push::MatchLease {
            author: keys.public_key().to_bytes().to_vec(),
            installation_id: "phone".into(),
            generation: 1,
            subscriptions: serde_json::json!([{
                "filter": {"kinds": [9], "#p": [keys.public_key().to_hex()]},
                "class": "default", "suppress": {"p_tags_max": 20},
            }]),
            expires_at: Utc::now().timestamp() + 3600,
            groups,
        };
        let context = |listed: bool, groups_enabled: bool| MatchContext {
            leases: vec![
                lease(&opted, true),
                lease(&legacy, false),
                lease(&outsider, true),
            ],
            memberships: [&opted, &legacy]
                .into_iter()
                .map(|keys| (channel, keys.public_key().to_bytes().to_vec()))
                .collect(),
            named_only: NamedOnlyChannels::default(),
            listed: listed.then_some(channel).into_iter().collect(),
            groups_enabled,
        };
        let job = |tags: &[&[&str]]| {
            let event = EventBuilder::new(Kind::Custom(9), "hi")
                .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
                .tags(
                    tags.iter()
                        .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
                )
                .sign_with_keys(&nostr::Keys::generate())
                .unwrap();
            buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event, Some(channel)),
                attempt: 1,
                ordinary_done: false,
            }
        };
        let authors = |wakes: Vec<buzz_db::push::WakeRequest>| -> Vec<Vec<u8>> {
            let mut authors: Vec<Vec<u8>> = wakes.into_iter().map(|wake| wake.author).collect();
            authors.sort();
            authors
        };
        let keys = |members: &[&nostr::Keys]| -> Vec<Vec<u8>> {
            let mut keys: Vec<Vec<u8>> = members
                .iter()
                .map(|member| member.public_key().to_bytes().to_vec())
                .collect();
            keys.sort();
            keys
        };
        let group = uuid::Uuid::new_v4().to_string();
        let (opted_hex, legacy_hex, outsider_hex) = (
            opted.public_key().to_hex(),
            legacy.public_key().to_hex(),
            outsider.public_key().to_hex(),
        );
        let tagged = job(&[
            &["g", &group],
            &["p", &opted_hex],
            &["p", &legacy_hex],
            &["p", &outsider_hex],
        ]);

        // Private channel: the member's opt-in waits for the group pass, the
        // outsider's does not (no group could wake them), and the legacy
        // lease is matched at once, its direct mention included.
        let private = context(false, true);
        assert!(needs_group_pass(&tagged, &private));
        assert_eq!(
            authors(match_job(&tagged, &private, Pass::Ordinary).unwrap()),
            keys(&[&legacy])
        );
        assert_eq!(
            authors(match_job(&tagged, &private, Pass::Group(None)).unwrap()),
            keys(&[&opted]),
            "the fallback matches the opted-in lease on its literal p tag"
        );

        // Listed channel: the outsider is mentioned in a channel where a
        // mention reaches a non-member, so their opt-in waits too.
        let listed = context(true, true);
        assert_eq!(
            authors(match_job(&tagged, &listed, Pass::Group(None)).unwrap()),
            keys(&[&opted, &outsider])
        );
        assert_eq!(
            authors(match_job(&tagged, &listed, Pass::Ordinary).unwrap()),
            keys(&[&legacy])
        );

        // Nothing waits when the job tags no group, or the switch is off.
        let direct = job(&[&["p", &opted_hex]]);
        assert!(!needs_group_pass(&direct, &private));
        assert_eq!(
            authors(match_job(&direct, &private, Pass::Ordinary).unwrap()),
            keys(&[&opted])
        );
        let off = context(false, false);
        assert!(!needs_group_pass(&tagged, &off));
        assert_eq!(
            authors(match_job(&tagged, &off, Pass::Ordinary).unwrap()),
            keys(&[&opted, &legacy])
        );

        // Only an opted-in outsider in a channel that is not listed (a DM, a
        // private channel): no group could wake them, so no read is needed.
        let dm = MatchContext {
            leases: vec![lease(&outsider, true), lease(&legacy, false)],
            memberships: [(channel, legacy.public_key().to_bytes().to_vec())]
                .into_iter()
                .collect(),
            ..context(false, true)
        };
        assert!(!needs_group_pass(&tagged, &dm));
    }

    /// A member of a mentionable group the event tags with `g` counts as
    /// `p`-tagged: their `#p` lease matches, the non-member exception lets
    /// them wake in a listed channel, and the deduplicated union of `p`
    /// tags and the group members it read is what
    /// `p_tags_max` compares, and an ignore filter's `#p` sees group
    /// members as it sees `p` tags. A `g` naming a
    /// group with no members in the context (not mentionable, unknown or
    /// not a UUID) changes nothing.
    /// A subscription that did not opt into groups reads literal `p` tags
    /// for all of it.
    /// Mutations: drop the expansion from `match_job`, count a person in two
    /// groups twice, match ignore filters without the expansion, skip the
    /// expansion for the non-member check, or expand subscriptions that did
    /// not opt in → RED.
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
        let received = Utc::now();
        let members: GroupMembers = [team, crew]
            .into_iter()
            .map(|group| {
                (
                    (group, received.timestamp_micros()),
                    vec![me.clone(), other_hex.clone()],
                )
            })
            .collect();
        let context = |sub: Value, member_of: Option<uuid::Uuid>| MatchContext {
            leases: vec![buzz_db::push::MatchLease {
                author: reader.public_key().to_bytes().to_vec(),
                installation_id: "phone".into(),
                generation: 1,
                subscriptions: serde_json::json!([sub]),
                expires_at: Utc::now().timestamp() + 3600,
                groups: sub.get("groups") == Some(&Value::Bool(true)),
            }],
            memberships: member_of
                .map(|channel| (channel, reader.public_key().to_bytes().to_vec()))
                .into_iter()
                .collect(),
            named_only: NamedOnlyChannels::default(),
            listed: [open].into_iter().collect(),
            groups_enabled: true,
        };
        let wakes = |sub: Value, channel: uuid::Uuid, member: bool, tags: &[&[&str]]| {
            let event = EventBuilder::new(Kind::Custom(9), "hi @team")
                .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
                .tags(
                    tags.iter()
                        .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
                )
                .sign_with_keys(&sender)
                .unwrap();
            let mut stored = buzz_core::StoredEvent::new(event, Some(channel));
            stored.received_at = received;
            let job = buzz_db::push::BatchedMatch {
                event: stored,
                attempt: 1,
                ordinary_done: false,
            };
            match_both(&job, &context(sub, member.then_some(channel)), &members)
                .unwrap()
                .len()
        };
        // Subscriptions that opted into groups (with the bounded limit that
        // requires), and their literal twins.
        let opted = |filter: Value| {
            serde_json::json!({
                "filter": filter, "class": "default",
                "groups": true, "suppress": {"p_tags_max": 20},
            })
        };
        let mine = opted(serde_json::json!({"kinds": [9], "#p": [me]}));
        let broad = opted(serde_json::json!({"kinds": [9]}));
        let mine_literal =
            serde_json::json!({"filter": {"kinds": [9], "#p": [me]}, "class": "default"});
        let broad_literal = serde_json::json!({"filter": {"kinds": [9]}, "class": "default"});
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
                "groups": true,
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
                event: {
                    let mut stored = buzz_core::StoredEvent::new(event, Some(private));
                    stored.received_at = received;
                    stored
                },
                attempt: 1,
                ordinary_done: false,
            }
        };
        let any_kind = opted(serde_json::json!({"#p": [me]}));
        assert_eq!(
            match_both(
                &job_of(9002),
                &context(any_kind.clone(), Some(private)),
                &members
            )
            .unwrap()
            .len(),
            0,
            "kind:9002 mentions nobody"
        );
        assert_eq!(
            match_both(&job_of(9), &context(any_kind, Some(private)), &members)
                .unwrap()
                .len(),
            1,
            "kind:9 mentions the group"
        );

        let both: &[&[&str]] = &[team_tag, &["g", &crew_id], &["p", &other_hex]];
        assert_eq!(wakes(capped(2), private, true, both), 1, "two people");
        let three: &[&[&str]] = &[team_tag, &["g", &crew_id], &["p", &third_hex]];
        assert_eq!(wakes(capped(2), private, true, three), 0, "three people");

        // A subscription that did not opt in reads literal `p` tags only: a
        // group mention neither wakes it, nor lets it wake a non-member,
        // nor counts toward its `p_tags_max`.
        assert_eq!(
            wakes(mine_literal.clone(), private, true, &[team_tag]),
            0,
            "literal, group only"
        );
        assert_eq!(
            wakes(broad_literal.clone(), open, false, &[team_tag]),
            0,
            "literal, non-member"
        );
        assert_eq!(
            wakes(broad_literal, private, true, &[team_tag]),
            1,
            "literal member, broad"
        );
        let literal_capped = serde_json::json!({
            "filter": {"kinds": [9], "#p": [me]}, "class": "default",
            "suppress": {"p_tags_max": 1},
        });
        let direct: &[&[&str]] = &[team_tag, &["g", &crew_id], &["p", &me]];
        assert_eq!(
            wakes(literal_capped, private, true, direct),
            1,
            "literal count is p tags only"
        );
        assert_eq!(
            wakes(mine_literal, private, true, &[&["p", &me]]),
            1,
            "literal, direct"
        );

        // A lease whose ignore filter names its own key in `#p` is not woken
        // by a group mention that reaches it, as for a direct `p`.
        let ignoring = serde_json::json!({
            "filter": {"kinds": [9]},
            "class": "default",
            "ignore": [{"#p": [me]}],
            "groups": true,
            "suppress": {"p_tags_max": 20},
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
            event: {
                let mut stored = buzz_core::StoredEvent::new(own, Some(private));
                stored.received_at = received;
                stored
            },
            attempt: 1,
            ordinary_done: false,
        };
        assert_eq!(
            match_both(&own, &context(mine.clone(), Some(private)), &members)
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
    use super::{
        channel_authorizes_wake, group_members_for_jobs, load_match_context, match_both,
        needs_group_pass, process_match_batch, GroupMembers, MatchContext, GROUP_READ_GATES,
    };
    use buzz_db::Scope;
    use nostr::{EventBuilder, Kind, Tag};
    use std::{collections::HashMap, sync::Arc};

    /// The batch's context and, read as the matcher reads it, the members of
    /// the groups the jobs tag that some lease waits on.
    async fn context_and_members(
        state: &crate::state::AppState,
        batch: &buzz_db::push::ClaimedMatchBatch,
    ) -> (MatchContext, GroupMembers) {
        let context = load_match_context(state, batch)
            .await
            .expect("match context");
        let waiting: Vec<_> = batch
            .jobs
            .iter()
            .filter(|job| needs_group_pass(job, &context))
            .collect();
        let members = if waiting.is_empty() {
            GroupMembers::new()
        } else {
            group_members_for_jobs(state, batch.community, &waiting)
                .await
                .expect("group read")
        };
        (context, members)
    }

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
                        groups: false,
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
                ordinary_done: false,
            });
        }
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs,
        };
        let (context, members) = context_and_members(&state, &batch).await;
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
                match_both(job, &context, &members)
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
                        groups: false,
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
                ordinary_done: false,
            });
        }
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs,
        };

        let (context, members) = context_and_members(&state, &batch).await;
        let woken: Vec<Vec<(Vec<u8>, String)>> = batch
            .jobs
            .iter()
            .map(|job| {
                match_both(job, &context, &members)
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
                    groups: false,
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
                ordinary_done: false,
            });
        }
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs,
        };
        let (context, members) = context_and_members(&state, &batch).await;
        let woken: Vec<usize> = batch
            .jobs
            .iter()
            .map(|job| match_both(job, &context, &members).expect("match").len())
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
            lease_groups: true,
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

    /// Real rows, a group of thousands: matching reads at most
    /// `MENTIONABLE_GROUP_READ_CAP` members per group, with the group's
    /// eligibility in the same statement, never its roster. A lease that
    /// opted into groups is suppressed by the overflow; one that did not
    /// keeps today's literal matching, so a direct mention plus the group
    /// still wakes it under `p_tags_max: 1`. A group that stops taking
    /// mentions reads as no members. The plan reads no more than the cap
    /// from channel_members per group, from the active-member index, so a
    /// group's 3,000 former members are never read.
    /// A read past its budget fails in time and leaves nothing running on
    /// the writer.
    /// Mutations: drop the per-group limit, the eligibility join or the
    /// active-member index (or its predicate match), expand a lease that
    /// did not opt in, or drop both the statement_timeout and the
    /// connection close on timeout → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_large_group_is_matched_through_a_bounded_read() {
        use crate::handlers::group_state_postgres_tests::{
            create_channel, edit_channel, make_group,
        };
        use buzz_db::channel_members::MENTIONABLE_GROUP_READ_CAP;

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
        let (opted, legacy) = (nostr::Keys::generate(), nostr::Keys::generate());
        let open = create_channel(&on, &tenant, &owner, &[]).await;
        for keys in [&opted, &legacy] {
            sqlx::query(
                "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
                 VALUES ($1, $2, $3, 'member')",
            )
            .bind(community.as_uuid())
            .bind(open)
            .bind(keys.public_key().to_bytes().to_vec())
            .execute(on.db.pool())
            .await
            .expect("join channel");
        }
        let team = make_group(&on, &tenant, &owner, &[&opted, &legacy]).await;
        let crew = make_group(&on, &tenant, &owner, &[]).await;
        for group in [team, crew] {
            edit_channel(&on, &tenant, &owner, group, &[&["mentionable", "true"]])
                .await
                .expect("mentionable");
        }
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             SELECT $1, $2, sha256(convert_to('large-' || i::text || $2::text, 'UTF8')), 'member' \
             FROM generate_series(1, 3000) AS i",
        )
        .bind(community.as_uuid())
        .bind(team)
        .execute(on.db.pool())
        .await
        .expect("members");

        // 3,000 former members in crew, whose rows stay: the read must not
        // walk past them.
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role, removed_at) \
             SELECT $1, $2, sha256(convert_to('former-' || i::text || $2::text, 'UTF8')), 'member', now() \
             FROM generate_series(1, 3000) AS i",
        )
        .bind(community.as_uuid())
        .bind(crew)
        .execute(on.db.pool())
        .await
        .expect("former members");
        sqlx::query("ANALYZE channel_members")
            .execute(on.db.pool())
            .await
            .expect("analyze");

        // The read: capped per group, with eligibility in the statement.
        let read_at = chrono::Utc::now();
        let read = |groups: Vec<uuid::Uuid>| {
            let on = on.clone();
            async move {
                let received: Vec<_> = groups.iter().map(|group| (*group, read_at)).collect();
                on.db
                    .mentionable_group_members_capped(
                        Scope::Channels(community, groups),
                        &received,
                        MENTIONABLE_GROUP_READ_CAP,
                        super::GROUP_READ_DEADLINE,
                    )
                    .await
                    .expect("read")
            }
        };
        let rows = read(vec![team, crew]).await;
        assert_eq!(
            rows.iter().filter(|(g, ..)| *g == team).count() as i64,
            MENTIONABLE_GROUP_READ_CAP
        );
        assert_eq!(
            rows.iter().filter(|(g, ..)| *g == crew).count(),
            1,
            "its owner"
        );
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) {}",
            buzz_db::channel_members::MENTIONABLE_GROUP_MEMBERS_SQL
        )))
        .bind(community.as_uuid())
        .bind(vec![team, crew])
        .bind(MENTIONABLE_GROUP_READ_CAP)
        .bind(vec![team, crew])
        .bind(vec![read_at, read_at])
        .fetch_all(on.db.pool())
        .await
        .expect("explain");
        let scans: Vec<&String> = plan
            .iter()
            .filter(|line| line.contains("on channel_members"))
            .collect();
        assert!(!scans.is_empty(), "{plan:#?}");
        assert!(
            scans
                .iter()
                .all(|scan| scan.contains("idx_channel_members_active")),
            "members are read from the active-member index: {plan:#?}"
        );
        // A scan node's own details are the lines below it indented deeper,
        // up to its first child (`->`). Only the membership scans are held
        // to this: a correct plan may still filter another relation.
        let indent = |line: &str| line.len() - line.trim_start().len();
        for (at, scan) in plan.iter().enumerate() {
            if !scan.contains("on channel_members") {
                continue;
            }
            let details = plan[at + 1..]
                .iter()
                .take_while(|line| indent(line) > indent(scan) && !line.contains("->"));
            for line in details {
                assert!(
                    !line.contains("Rows Removed by Filter"),
                    "a former member is read and dropped: {plan:#?}"
                );
            }
        }
        for scan in scans {
            let rows: i64 = scan
                .split("rows=")
                .nth(1)
                .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|n| n.parse().ok())
                .unwrap_or_else(|| panic!("{plan:#?}"));
            assert!(
                rows <= MENTIONABLE_GROUP_READ_CAP,
                "a roster scan read {rows} rows: {plan:#?}"
            );
        }

        // A read that runs out of budget stops at the database and gives up
        // its connection: with the members locked away, it fails within
        // its budget and leaves no statement behind waiting on the lock.
        let mut holder = on.db.pool().begin().await.expect("lock holder");
        sqlx::query("LOCK TABLE channel_members IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *holder)
            .await
            .expect("lock");
        let started = std::time::Instant::now();
        let cut = on
            .db
            .mentionable_group_members_capped(
                Scope::Channels(community, vec![team]),
                &[(team, read_at)],
                MENTIONABLE_GROUP_READ_CAP,
                std::time::Duration::from_millis(300),
            )
            .await;
        assert!(cut.is_err(), "a locked read runs out of budget");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        let waiting = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE query LIKE '%CROSS JOIN LATERAL (SELECT cm.pubkey FROM channel_members%' \
                   AND pid <> pg_backend_pid() AND state = 'active'",
            )
            .fetch_one(&mut *on.db.pool().acquire().await.expect("probe"))
            .await
            .expect("activity")
        };
        let mut left = waiting().await;
        for _ in 0..20 {
            if left == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            left = waiting().await;
        }
        assert_eq!(left, 0, "the cut-off read still runs on the writer");
        holder.rollback().await.expect("unlock");

        for (keys, sub) in [
            (
                &opted,
                serde_json::json!({
                    "filter": {"kinds": [9], "#p": [opted.public_key().to_hex()]},
                    "class": "default", "groups": true, "suppress": {"p_tags_max": 20},
                }),
            ),
            (
                &legacy,
                serde_json::json!({
                    "filter": {"kinds": [9], "#p": [legacy.public_key().to_hex()]},
                    "class": "default", "suppress": {"p_tags_max": 1},
                }),
            ),
        ] {
            assert_eq!(
                buzz_db::push::replace_active_lease(
                    on.db.pool(),
                    community,
                    &keys.public_key().to_bytes(),
                    "phone",
                    buzz_db::push::LeaseVersion {
                        source_event_id: keys.public_key().as_bytes(),
                        source_created_at: 10,
                        generation: 1,
                        expires_at: i64::MAX / 2,
                    },
                    buzz_db::push::ActiveLease {
                        endpoint_hash: keys.public_key().as_bytes(),
                        endpoint_grant: "opaque-grant",
                        max_class: "default",
                        subscriptions: &serde_json::json!([sub]),
                        groups: sub.get("groups").is_some(),
                    },
                )
                .await
                .expect("activate lease"),
                buzz_db::push::ReplaceLeaseOutcome::Accepted
            );
        }
        let team_id = team.to_string();
        let job = |tags: Vec<[String; 2]>| {
            let event = EventBuilder::new(Kind::Custom(9), "hi")
                .tag(Tag::parse(["h", &open.to_string()]).unwrap())
                .tags(tags.iter().map(|tag| Tag::parse(tag).unwrap()))
                .sign_with_keys(&owner)
                .unwrap();
            buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event, Some(open)),
                attempt: 1,
                ordinary_done: false,
            }
        };
        let g = || ["g".to_string(), team_id.clone()];
        let p = |keys: &nostr::Keys| ["p".to_string(), keys.public_key().to_hex()];
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs: vec![job(vec![g()]), job(vec![g(), p(&legacy)])],
        };
        let (context, members) = context_and_members(&on, &batch).await;
        let authors = |job: &buzz_db::push::BatchedMatch| -> Vec<Vec<u8>> {
            let mut authors: Vec<Vec<u8>> = match_both(job, &context, &members)
                .expect("match")
                .into_iter()
                .map(|wake| wake.author)
                .collect();
            authors.sort();
            authors
        };
        assert!(
            authors(&batch.jobs[0]).is_empty(),
            "group only: the opted lease overflows, the legacy lease is not mentioned"
        );
        assert_eq!(
            authors(&batch.jobs[1]),
            vec![legacy.public_key().to_bytes().to_vec()],
            "direct plus the group: the legacy lease counts its own p tags only"
        );

        // A group that stops taking mentions reads as no members.
        edit_channel(&on, &tenant, &owner, team, &[&["mentionable", "false"]])
            .await
            .expect("not mentionable");
        assert!(read(vec![team]).await.is_empty());
    }

    /// Real rows, through the real join, leave and rejoin events: a group
    /// mention wakes only members whose current membership began before the
    /// relay received the message, however late the match runs. A member
    /// from before the message is woken; one who joined after it is not; one
    /// who left and rejoined after it is not (their first join predates the
    /// message, their current membership does not). A later message in the
    /// same batch wakes all three.
    /// Mutations: drop the start filter from `MENTIONABLE_GROUP_MEMBERS_SQL`,
    /// or drop `member_since` from the membership writer a rejoin goes
    /// through (`put_members_on`) → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_delayed_match_does_not_wake_someone_who_joined_the_group_after_the_message() {
        use crate::handlers::group_state_postgres_tests::{
            create_channel, edit_channel, http_auth, make_group,
        };

        let base = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let mut state = (*base).clone();
        let mut config = (*state.config).clone();
        config.mentionable_groups = true;
        state.config = std::sync::Arc::new(config);
        let on = std::sync::Arc::new(state);
        let host = format!("push-late-join-{}.local", uuid::Uuid::new_v4().simple());
        let community = on
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let owner = nostr::Keys::generate();
        let (before, after, rejoiner) = (
            nostr::Keys::generate(),
            nostr::Keys::generate(),
            nostr::Keys::generate(),
        );
        let open = create_channel(&on, &tenant, &owner, &[]).await;
        for keys in [&before, &after, &rejoiner] {
            sqlx::query(
                "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
                 VALUES ($1, $2, $3, 'member')",
            )
            .bind(community.as_uuid())
            .bind(open)
            .bind(keys.public_key().to_bytes().to_vec())
            .execute(on.db.pool())
            .await
            .expect("join channel");
            let sub = serde_json::json!({
                "filter": {"kinds": [9], "#p": [keys.public_key().to_hex()]},
                "class": "default", "groups": true, "suppress": {"p_tags_max": 20},
            });
            assert_eq!(
                buzz_db::push::replace_active_lease(
                    on.db.pool(),
                    community,
                    &keys.public_key().to_bytes(),
                    "phone",
                    buzz_db::push::LeaseVersion {
                        source_event_id: keys.public_key().as_bytes(),
                        source_created_at: 10,
                        generation: 1,
                        expires_at: i64::MAX / 2,
                    },
                    buzz_db::push::ActiveLease {
                        endpoint_hash: keys.public_key().as_bytes(),
                        endpoint_grant: "opaque-grant",
                        max_class: "default",
                        subscriptions: &serde_json::json!([sub]),
                        groups: true,
                    },
                )
                .await
                .expect("activate lease"),
                buzz_db::push::ReplaceLeaseOutcome::Accepted
            );
        }
        let team = make_group(&on, &tenant, &owner, &[&before, &rejoiner]).await;
        edit_channel(&on, &tenant, &owner, team, &[&["mentionable", "true"]])
            .await
            .expect("mentionable");
        let change = |kind: u16, keys: &nostr::Keys| {
            let on = on.clone();
            let tenant = tenant.clone();
            let owner = owner.clone();
            let tags = [
                Tag::parse(["h", &team.to_string()]).unwrap(),
                Tag::parse(["p", &keys.public_key().to_hex()]).unwrap(),
            ];
            async move {
                let event = EventBuilder::new(Kind::Custom(kind), "")
                    .tags(tags)
                    .sign_with_keys(&owner)
                    .unwrap();
                let result =
                    crate::handlers::ingest::ingest_event(&on, &tenant, event, http_auth(&owner))
                        .await
                        .expect("membership change");
                assert!(result.accepted, "{}", result.message);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        let tick = || tokio::time::sleep(std::time::Duration::from_millis(20));
        let mention = || {
            let event = EventBuilder::new(Kind::Custom(9), "hi @team")
                .tag(Tag::parse(["h", &open.to_string()]).unwrap())
                .tag(Tag::parse(["g", &team.to_string()]).unwrap())
                .sign_with_keys(&owner)
                .unwrap();
            buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event, Some(open)),
                attempt: 1,
                ordinary_done: false,
            }
        };

        // The rejoiner is a member from the start, leaves, and the message
        // arrives while they are away; the late joiner is not yet a member.
        change(9001, &rejoiner).await;
        let early = mention();
        tick().await;
        change(9000, &after).await;
        change(9000, &rejoiner).await;
        let late = mention();

        // The match runs now, after both joins, for both messages at once.
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs: vec![early, late],
        };
        let (context, members) = context_and_members(&on, &batch).await;
        let woken = |job: &buzz_db::push::BatchedMatch| -> Vec<Vec<u8>> {
            let mut authors: Vec<Vec<u8>> = match_both(job, &context, &members)
                .expect("match")
                .into_iter()
                .map(|wake| wake.author)
                .collect();
            authors.sort();
            authors
        };
        let keys = |members: &[&nostr::Keys]| -> Vec<Vec<u8>> {
            let mut keys: Vec<Vec<u8>> = members
                .iter()
                .map(|member| member.public_key().to_bytes().to_vec())
                .collect();
            keys.sort();
            keys
        };
        assert_eq!(
            woken(&batch.jobs[0]),
            keys(&[&before]),
            "a message from before the join or rejoin wakes only the member who was there"
        );
        assert_eq!(
            woken(&batch.jobs[1]),
            keys(&[&before, &after, &rejoiner]),
            "a message after every join wakes them all"
        );
    }

    /// Real rows: a lease that did not opt into groups is matched as a
    /// member of a listed stream by a message that tags a group they are in;
    /// they leave the stream with the wake still queued. The claimed wake
    /// carries its lease's opt-in (none), so delivery does not let the group
    /// stand in for the membership they lost. The same wake for a lease that
    /// opted in is delivered.
    /// A channel member on an opted-in lease who is in none of the tagged
    /// groups was matched through a broad filter; once they leave the stream,
    /// the `g` tag does not stand in for the membership they lost.
    /// An older relay's rewrite of the lease (a new generation, no
    /// groups_generation) drops the opt-in.
    /// Mutation: drop the `lease_groups` check at delivery, read it from
    /// anything but the wake's lease row, count a groups_generation that
    /// is not the lease's generation, or admit any `g` tag at delivery
    /// without the membership read → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_queued_wake_does_not_reach_a_reader_who_left_unless_the_lease_opted_in() {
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
        let host = format!("push-left-{}.local", uuid::Uuid::new_v4().simple());
        let community = on
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let owner = nostr::Keys::generate();
        let stream = create_channel(&on, &tenant, &owner, &[]).await;
        assert!(!on
            .db
            .listed_channels_among(Scope::Channels(community, vec![stream]))
            .await
            .expect("listed")
            .is_empty());
        let (legacy, opted, bystander) = (
            nostr::Keys::generate(),
            nostr::Keys::generate(),
            nostr::Keys::generate(),
        );
        let team = make_group(&on, &tenant, &owner, &[&legacy, &opted]).await;
        edit_channel(&on, &tenant, &owner, team, &[&["mentionable", "true"]])
            .await
            .expect("mentionable");
        let membership = |keys: &nostr::Keys, join: bool| {
            let on = on.clone();
            let pubkey = keys.public_key().to_bytes().to_vec();
            async move {
                let sql = if join {
                    "INSERT INTO channel_members (community_id, channel_id, pubkey, role) VALUES ($1, $2, $3, 'member')"
                } else {
                    "DELETE FROM channel_members WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3"
                };
                sqlx::query(sql)
                    .bind(community.as_uuid())
                    .bind(stream)
                    .bind(pubkey)
                    .execute(on.db.pool())
                    .await
                    .expect("membership");
            }
        };
        for (keys, groups) in [(&legacy, false), (&opted, true), (&bystander, true)] {
            membership(keys, true).await;
            let sub = if groups {
                serde_json::json!({"filter": {"kinds": [9]}, "class": "default",
                    "groups": true, "suppress": {"p_tags_max": 20}})
            } else {
                serde_json::json!({"filter": {"kinds": [9]}, "class": "default"})
            };
            assert_eq!(
                buzz_db::push::replace_active_lease(
                    on.db.pool(),
                    community,
                    &keys.public_key().to_bytes(),
                    "phone",
                    buzz_db::push::LeaseVersion {
                        source_event_id: keys.public_key().as_bytes(),
                        source_created_at: 10,
                        generation: 1,
                        expires_at: i64::MAX / 2,
                    },
                    buzz_db::push::ActiveLease {
                        endpoint_hash: keys.public_key().as_bytes(),
                        endpoint_grant: "opaque-grant",
                        max_class: "default",
                        subscriptions: &serde_json::json!([sub]),
                        groups,
                    },
                )
                .await
                .expect("activate lease"),
                buzz_db::push::ReplaceLeaseOutcome::Accepted
            );
        }
        let event = EventBuilder::new(Kind::Custom(9), "hi @team")
            .tag(Tag::parse(["h", &stream.to_string()]).unwrap())
            .tag(Tag::parse(["g", &team.to_string()]).unwrap())
            .sign_with_keys(&owner)
            .unwrap();
        let stored = crate::handlers::ingest::ingest_event(
            &on,
            &tenant,
            event.clone(),
            crate::handlers::group_state_postgres_tests::http_auth(&owner),
        )
        .await
        .expect("ingest");
        assert!(stored.accepted, "{}", stored.message);
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs: vec![buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event, Some(stream)),
                attempt: 1,
                ordinary_done: false,
            }],
        };
        let (context, members) = context_and_members(&on, &batch).await;
        let wakes = match_both(&batch.jobs[0], &context, &members).expect("match");
        assert_eq!(wakes.len(), 3, "all are stream members at match");
        on.db
            .enqueue_push_wakes(Scope::Community(community), &wakes)
            .await
            .expect("enqueue");
        membership(&legacy, false).await;
        membership(&opted, false).await;
        membership(&bystander, false).await;

        let claimed = on
            .db
            .claim_due_push_wakes(
                Scope::Community(community),
                10,
                chrono::Utc::now() + chrono::TimeDelta::seconds(60),
            )
            .await
            .expect("claim");
        assert_eq!(claimed.len(), 3);
        for wake in &claimed {
            let is_opted = wake.author == opted.public_key().to_bytes().to_vec();
            let opted_in = is_opted || wake.author == bystander.public_key().to_bytes().to_vec();
            assert_eq!(
                wake.lease_groups, opted_in,
                "the opt-in is read from the wake's lease"
            );
            assert_eq!(
                channel_authorizes_wake(&on, wake, stream)
                    .await
                    .expect("revalidate"),
                is_opted,
                "left the stream: only a group member on an opted-in lease is still mentioned"
            );
        }

        // An older relay rewrites the opted-in lease: it bumps the
        // generation and knows nothing of groups_generation. The opt-in no
        // longer counts, at match or at delivery.
        let groups_of = |rows: Vec<buzz_db::push::MatchLease>| -> Vec<(Vec<u8>, bool)> {
            let mut rows: Vec<_> = rows.into_iter().map(|l| (l.author, l.groups)).collect();
            rows.sort();
            rows
        };
        let mut expected = vec![
            (legacy.public_key().to_bytes().to_vec(), false),
            (opted.public_key().to_bytes().to_vec(), true),
            (bystander.public_key().to_bytes().to_vec(), true),
        ];
        expected.sort();
        assert_eq!(
            groups_of(
                on.db
                    .active_push_match_leases(Scope::Community(community))
                    .await
                    .expect("leases")
            ),
            expected
        );
        sqlx::query(
            "UPDATE push_leases SET generation = generation + 1, subscriptions = '[]'::jsonb \
             WHERE community_id = $1 AND author = ANY($2)",
        )
        .bind(community.as_uuid())
        .bind(vec![
            opted.public_key().to_bytes().to_vec(),
            bystander.public_key().to_bytes().to_vec(),
        ])
        .execute(on.db.pool())
        .await
        .expect("older relay rewrite");
        assert!(
            groups_of(
                on.db
                    .active_push_match_leases(Scope::Community(community))
                    .await
                    .expect("leases")
            )
            .iter()
            .all(|(_, groups)| !groups),
            "a rewrite that drops the opt-in drops it for good"
        );
    }

    /// Real rows: a message in a listed channel that tags a mentionable
    /// group with `g` wakes a group member who is not in the channel, and
    /// send-time revalidation lets it through from the stored event alone,
    /// as for `p`. With the relay's switch off, or for a group that is not
    /// mentionable, the `g` wakes nobody.
    /// The sender is never mentioned by their own group mention, and a
    /// channel member's wake survives their leaving the group.
    /// Mutations: drop the group expansion at match, the `g` path at
    /// delivery, the sender or switch check in `was_in_tagged_group`, the
    /// membership read there, or the switch check in `mentionable_groups` → RED.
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
            "groups": true,
            "suppress": {"p_tags_max": 20},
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
                    groups: true,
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
                ordinary_done: false,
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
            let (context, members) = context_and_members(state, batch).await;
            batch
                .jobs
                .iter()
                .map(|job| match_both(job, &context, &members).expect("match").len())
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
            lease_groups: true,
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
        // The group mentions its members, never its sender, who is one too,
        // and never someone who was in none of the groups it tags.
        let owner_bytes = owner.public_key().to_bytes().to_vec();
        let stored = &batch.jobs[0].event;
        let wake_for = |author: &[u8]| buzz_db::push::ClaimedWake {
            author: author.to_vec(),
            ..wake.clone()
        };
        assert!(super::was_in_tagged_group(&on, &wake, stored)
            .await
            .expect("read"));
        assert!(
            !super::was_in_tagged_group(&on, &wake_for(&owner_bytes), stored)
                .await
                .expect("read"),
            "the sender is not mentioned by their own group mention"
        );
        let stranger = nostr::Keys::generate().public_key().to_bytes().to_vec();
        assert!(
            !super::was_in_tagged_group(&on, &wake_for(&stranger), stored)
                .await
                .expect("read"),
            "someone in none of the tagged groups is not mentioned by them"
        );
        assert!(
            !channel_authorizes_wake(&on, &wake_for(&stranger), open)
                .await
                .expect("revalidate"),
            "a `g` tag alone lets no one through at delivery"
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
        // Removed from the group after the message arrived, the reader still
        // counts as a member at arrival and gets the push for a listed
        // channel they can read either way.
        assert!(
            channel_authorizes_wake(&on, &wake, open)
                .await
                .expect("revalidate"),
            "they were a member when the message arrived"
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
    /// The `g` mirror of `nonmember_mentions_wake_only_in_listed_channels`:
    /// a group member outside the channel, on a lease that opted into
    /// groups, is woken by a `g` mention only in a listed channel, never in
    /// a private, unlisted or system one, and is not added to it. Send-time
    /// revalidation agrees, and a channel that turns private stops the wake.
    /// Mutations: drop the listed check at match or delivery, or let a
    /// non-member through on any `g` without the opt-in → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn nonmember_group_mentions_wake_only_in_listed_channels() {
        use crate::handlers::group_state_postgres_tests::{
            create_channel, edit_channel, http_auth, make_group,
        };
        use crate::handlers::ingest::ingest_event;

        let base = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let mut state = (*base).clone();
        let mut config = (*state.config).clone();
        config.mentionable_groups = true;
        state.config = std::sync::Arc::new(config);
        let state = std::sync::Arc::new(state);
        let host = format!(
            "push-group-nonmember-{}.local",
            uuid::Uuid::new_v4().simple()
        );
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
        let team = make_group(&state, &tenant, &owner, &[&outsider]).await;
        edit_channel(&state, &tenant, &owner, team, &[&["mentionable", "true"]])
            .await
            .expect("mentionable");

        let subscriptions = serde_json::json!([{
            "filter": {"kinds": [9], "#p": [me]},
            "class": "default",
            "groups": true,
            "suppress": {"p_tags_max": 20},
            "ignore": [{"kinds": [9], "authors": [me]}],
        }]);
        assert_eq!(
            buzz_db::push::replace_active_lease(
                state.db.pool(),
                community,
                &outsider.public_key().to_bytes(),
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
                    groups: true,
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
                event = event.tag(Tag::parse(["g", &team.to_string()]).unwrap());
            }
            let event = event.sign_with_keys(&owner).unwrap();
            let id = event.id;
            let stored = ingest_event(&state, &tenant, event, http_auth(&owner))
                .await
                .expect("ingest message");
            assert!(stored.accepted, "{}", stored.message);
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
                ordinary_done: false,
            });
        }
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs,
        };
        let (context, members) = context_and_members(&state, &batch).await;
        let woken: Vec<usize> = batch
            .jobs
            .iter()
            .map(|job| match_both(job, &context, &members).expect("match").len())
            .collect();
        assert_eq!(
            woken,
            vec![1, 0, 0, 0, 0],
            "only the group mention in the listed channel wakes the non-member"
        );
        assert!(
            !state
                .db
                .is_member(Scope::Channel(community, open), &outsider_bytes)
                .await
                .expect("membership"),
            "a group mention does not add the non-member"
        );

        let wake =
            |job: &buzz_db::push::BatchedMatch, lease_groups: bool| buzz_db::push::ClaimedWake {
                community,
                id: uuid::Uuid::new_v4(),
                claim_id: uuid::Uuid::new_v4(),
                event_id: job.event.event.id.as_bytes().to_vec(),
                channel_id: job.event.channel_id,
                author: outsider_bytes.clone(),
                installation_id: "phone".into(),
                lease_generation: 1,
                endpoint_grant: "opaque-grant".into(),
                lease_groups,
                class: "default".into(),
                expires_at: i64::MAX / 2,
                queued_at: chrono::Utc::now(),
                attempt: 1,
            };
        let authorizes = |index: usize, channel: uuid::Uuid, lease_groups: bool| {
            let wake = wake(&batch.jobs[index], lease_groups);
            let state = &state;
            async move {
                channel_authorizes_wake(state, &wake, channel)
                    .await
                    .expect("revalidate")
            }
        };
        assert!(
            authorizes(0, open, true).await,
            "group mention in a listed channel"
        );
        assert!(
            !authorizes(0, open, false).await,
            "a lease that did not opt in"
        );
        assert!(!authorizes(1, open, true).await, "plain message");
        assert!(!authorizes(2, private, true).await, "private channel");
        assert!(!authorizes(3, unlisted, true).await, "unlisted channel");
        assert!(!authorizes(4, system, true).await, "system channel");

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
            !authorizes(0, open, true).await,
            "a channel that turned private stops the wake"
        );
    }

    /// Real rows through `process_match_batch`. Ordinary alerts never wait on
    /// the group read: while it is outstanding, a literal lease's wake is
    /// already queued. A failed read retries the job for the group pass
    /// alone: the queue row records that the ordinary pass is done, and the
    /// retry wakes the group member without matching again a lease that
    /// appeared in between (the stand-in for a mute lifted between
    /// attempts). On the last attempt a failed read falls back to the
    /// literal `p` tag, and the job is done.
    /// Mutations: read the groups before enqueueing the ordinary wakes,
    /// drop the `ordinary_done` mark from the retry, run the ordinary pass
    /// for a marked job, or drop the literal fallback on the last attempt →
    /// RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn ordinary_wakes_do_not_wait_on_the_group_read_and_a_retry_runs_only_the_group_work() {
        use crate::handlers::group_state_postgres_tests::{
            create_channel, edit_channel, http_auth, make_group,
        };
        use crate::handlers::ingest::ingest_event;

        let base = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let mut state = (*base).clone();
        let mut config = (*state.config).clone();
        config.mentionable_groups = true;
        state.config = std::sync::Arc::new(config);
        let state = std::sync::Arc::new(state);
        let host = format!("push-retry-{}.local", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let owner = nostr::Keys::generate();
        let (legacy, late, grouper) = (
            nostr::Keys::generate(),
            nostr::Keys::generate(),
            nostr::Keys::generate(),
        );
        let open = create_channel(&state, &tenant, &owner, &[]).await;
        let team = make_group(&state, &tenant, &owner, &[&grouper]).await;
        edit_channel(&state, &tenant, &owner, team, &[&["mentionable", "true"]])
            .await
            .expect("mentionable");
        let lease = |keys: &nostr::Keys, member: bool, groups: bool| {
            let state = state.clone();
            let pubkey = keys.public_key().to_bytes().to_vec();
            let hash = *keys.public_key().as_bytes();
            async move {
                if member {
                    sqlx::query(
                        "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
                         VALUES ($1, $2, $3, 'member')",
                    )
                    .bind(community.as_uuid())
                    .bind(open)
                    .bind(&pubkey)
                    .execute(state.db.pool())
                    .await
                    .expect("join channel");
                }
                let sub = serde_json::json!({
                    "filter": {"kinds": [9]}, "class": "default",
                    "suppress": {"p_tags_max": 20},
                });
                let sub = if groups {
                    serde_json::json!({
                        "filter": {"kinds": [9], "#p": [hex::encode(&pubkey)]},
                        "class": "default", "groups": true, "suppress": {"p_tags_max": 20},
                    })
                } else {
                    sub
                };
                assert_eq!(
                    buzz_db::push::replace_active_lease(
                        state.db.pool(),
                        community,
                        &pubkey,
                        "phone",
                        buzz_db::push::LeaseVersion {
                            source_event_id: &hash,
                            source_created_at: 10,
                            generation: 1,
                            expires_at: i64::MAX / 2,
                        },
                        buzz_db::push::ActiveLease {
                            endpoint_hash: &hash,
                            endpoint_grant: "opaque-grant",
                            max_class: "default",
                            subscriptions: &serde_json::json!([sub]),
                            groups,
                        },
                    )
                    .await
                    .expect("activate lease"),
                    buzz_db::push::ReplaceLeaseOutcome::Accepted
                );
            }
        };
        lease(&legacy, true, false).await;
        lease(&grouper, false, true).await;

        let send = |tags: Vec<Tag>| {
            let state = state.clone();
            let tenant = tenant.clone();
            let owner = owner.clone();
            async move {
                let event = EventBuilder::new(Kind::Custom(9), "hi @team")
                    .tag(Tag::parse(["h", &open.to_string()]).unwrap())
                    .tags(tags)
                    .sign_with_keys(&owner)
                    .unwrap();
                let id = event.id;
                let stored = ingest_event(&state, &tenant, event, http_auth(&owner))
                    .await
                    .expect("ingest message");
                assert!(stored.accepted, "{}", stored.message);
                state
                    .db
                    .get_event_by_id(Scope::Community(community), id.as_bytes())
                    .await
                    .expect("load message")
                    .expect("stored message")
            }
        };
        // Claim the job by hand: a queue row on `attempt`, fenced by a new
        // claim, as the matcher's claim leaves it.
        let claim = |event: buzz_core::StoredEvent, attempt: i32| {
            let state = state.clone();
            async move {
                let claim_id = uuid::Uuid::new_v4();
                let id = event.event.id.as_bytes().to_vec();
                let ordinary_done: bool = sqlx::query_scalar(
                    "INSERT INTO push_match_queue (community_id, event_id, state, attempts, \
                         claim_id, lease_until) \
                     VALUES ($1, $2, 'matching', $3, $4, now() + interval '1 minute') \
                     ON CONFLICT (community_id, event_id) DO UPDATE SET state = 'matching', \
                         attempts = EXCLUDED.attempts, claim_id = EXCLUDED.claim_id, \
                         lease_until = EXCLUDED.lease_until \
                     RETURNING COALESCE(ordinary_done, false)",
                )
                .bind(community.as_uuid())
                .bind(&id)
                .bind(attempt)
                .bind(claim_id)
                .fetch_one(state.db.pool())
                .await
                .expect("claim job");
                buzz_db::push::ClaimedMatchBatch {
                    community,
                    claim_id,
                    jobs: vec![buzz_db::push::BatchedMatch {
                        event,
                        attempt,
                        ordinary_done,
                    }],
                }
            }
        };
        let queued = |event_id: Vec<u8>| {
            let state = state.clone();
            async move {
                let mut authors: Vec<Vec<u8>> = sqlx::query_scalar(
                    "SELECT author FROM push_wake_outbox WHERE community_id = $1 AND event_id = $2",
                )
                .bind(community.as_uuid())
                .bind(event_id)
                .fetch_all(state.db.pool())
                .await
                .expect("outbox");
                authors.sort();
                authors
            }
        };
        let queue_row = |event_id: Vec<u8>| {
            let state = state.clone();
            async move {
                sqlx::query_as::<_, (String, Option<bool>)>(
                    "SELECT state, ordinary_done FROM push_match_queue \
                     WHERE community_id = $1 AND event_id = $2",
                )
                .bind(community.as_uuid())
                .bind(event_id)
                .fetch_optional(state.db.pool())
                .await
                .expect("queue row")
            }
        };
        let who = |keys: &[&nostr::Keys]| -> Vec<Vec<u8>> {
            let mut keys: Vec<Vec<u8>> = keys
                .iter()
                .map(|keys| keys.public_key().to_bytes().to_vec())
                .collect();
            keys.sort();
            keys
        };

        let gate = Arc::new(tokio::sync::Notify::new());
        GROUP_READ_GATES
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(community, gate.clone());

        // Attempt 1: the group read is held. The literal lease's wake is
        // queued while it is outstanding; the read then fails.
        let event = send(vec![Tag::parse(["g", &team.to_string()]).unwrap()]).await;
        let event_id = event.event.id.as_bytes().to_vec();
        let batch = claim(event.clone(), 1).await;
        let matcher = {
            let state = state.clone();
            tokio::spawn(async move { process_match_batch(&state, batch).await })
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while queued(event_id.clone()).await != who(&[&legacy]) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the ordinary wake is queued while the group read is outstanding");
        assert!(!matcher.is_finished(), "the group read is still held");
        gate.notify_one();
        matcher.await.expect("matcher");
        assert_eq!(queued(event_id.clone()).await, who(&[&legacy]));
        assert_eq!(
            queue_row(event_id.clone()).await,
            Some(("pending".to_string(), Some(true))),
            "retried, with the ordinary pass recorded"
        );

        // Between the attempts, another literal lease appears. Attempt 2
        // reads the groups for real and runs the group pass alone.
        lease(&late, true, false).await;
        GROUP_READ_GATES.lock().unwrap().take();
        let batch = claim(event.clone(), 2).await;
        assert!(batch.jobs[0].ordinary_done);
        process_match_batch(&state, batch).await;
        assert_eq!(
            queued(event_id.clone()).await,
            who(&[&legacy, &grouper]),
            "the group member is woken; the lease that appeared since is not matched again"
        );
        assert_eq!(queue_row(event_id).await, None, "the job is done");

        // The last attempt: the read fails and the opted-in lease is matched
        // on its literal `p` tag, so a direct mention is not lost.
        let gate = Arc::new(tokio::sync::Notify::new());
        gate.notify_one();
        GROUP_READ_GATES
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(community, gate);
        let direct = send(vec![
            Tag::parse(["g", &team.to_string()]).unwrap(),
            Tag::parse(["p", &grouper.public_key().to_hex()]).unwrap(),
        ])
        .await;
        let direct_id = direct.event.id.as_bytes().to_vec();
        let batch = claim(direct, buzz_db::push::MAX_MATCH_ATTEMPTS).await;
        process_match_batch(&state, batch).await;
        GROUP_READ_GATES.lock().unwrap().take();
        assert_eq!(
            queued(direct_id.clone()).await,
            who(&[&legacy, &late, &grouper]),
            "the direct mention is woken on the last attempt"
        );
        assert_eq!(queue_row(direct_id).await, None, "the job is done");
    }
}
