//! Durable NIP-PL event matcher and gateway delivery worker.

use buzz_db::{push::MatchStage, Scope};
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
///
/// Two loops run side by side, each with one batch in flight. The ordinary
/// loop matches every lease that does not wait on a group and never awaits a
/// group read, so a slow read in one community cannot delay another's claim.
/// A job that an opted-in lease still waits on is handed to the group loop in
/// the same transaction as the ordinary wakes, and that loop reads the groups.
pub async fn run_matcher(state: Arc<AppState>) {
    run_push_task(state.config.push_enabled, &state.push_cancel, async {
        let handed_off = tokio::sync::Notify::new();
        tokio::join!(
            matcher_loop(&state, MatchStage::Ordinary, &handed_off),
            matcher_loop(&state, MatchStage::Group, &handed_off),
        );
    })
    .await;
}

async fn matcher_loop(state: &AppState, stage: MatchStage, handed_off: &tokio::sync::Notify) {
    let mut idle_delay = IDLE_POLL_FLOOR;
    let mut last_reap = tokio::time::Instant::now();
    loop {
        if stage == MatchStage::Ordinary && last_reap.elapsed() >= REAP_INTERVAL {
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
            .claim_due_push_match_batch(Scope::Fleet, stage, MATCH_BATCH_LIMIT, until)
            .await
        {
            Ok(Some(batch)) => {
                idle_delay = IDLE_POLL_FLOOR;
                match stage {
                    MatchStage::Ordinary => {
                        // Wake the group loop on this pod only for a handoff
                        // that committed.
                        if process_match_batch(state, batch).await {
                            handed_off.notify_one();
                        }
                    }
                    MatchStage::Group => process_group_batch(state, batch).await,
                }
            }
            Ok(None) => {
                let idle = tokio::time::sleep(idle_delay);
                match stage {
                    MatchStage::Ordinary => idle.await,
                    MatchStage::Group => tokio::select! {
                        _ = idle => {},
                        _ = handed_off.notified() => {},
                    },
                }
                idle_delay = (idle_delay * 2).min(IDLE_POLL_CEILING);
            }
            Err(e) => {
                error!("push matcher claim failed: {e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

/// Per-batch state shared by every job: the active leases the jobs could wake,
/// the exact (channel, lease author) membership pairs they can consult, the
/// batch's named-only channels (system channels and any type added later), and
/// its listed channels, where a mention reaches a non-member. The members of
/// the groups the jobs tag are not part of it: the group stage reads them,
/// only for jobs that some opted-in lease waits on (see
/// [`process_group_batch`]).
struct MatchContext {
    skip_agents_only: bool,
    leases: Vec<buzz_db::push::MatchLease>,
    memberships: HashSet<(uuid::Uuid, Vec<u8>)>,
    named_only: NamedOnlyChannels,
    listed: std::collections::HashSet<uuid::Uuid>,
    /// The relay's `mentionable_groups` switch. Off, no lease waits on a group.
    groups_enabled: bool,
}

use buzz_db::channel_members::MENTIONED_GROUP_READ_CAP;

/// The members (hex) of a group at the moment the relay received a message,
/// keyed by the group and that moment in microseconds. A group recipient is a
/// member whose current membership began no later than the relay received the
/// message, so a match that runs late never wakes someone who joined in the
/// meantime.
type GroupMembers = HashMap<(uuid::Uuid, i64), Vec<String>>;

/// How long a batch's group member read may take: connection checkout and
/// statement, which the database also stops.
const GROUP_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

/// Test hook: a community listed here has each delivery-time group membership
/// check stalled by the given time, so a test can expire the claim during it.
#[cfg(test)]
static GROUP_CHECK_STALLS: std::sync::Mutex<
    Option<HashMap<buzz_core::CommunityId, std::time::Duration>>,
> = std::sync::Mutex::new(None);

#[cfg(test)]
async fn stall_group_check(community: buzz_core::CommunityId) {
    let stall = GROUP_CHECK_STALLS.lock().ok().and_then(|stalls| {
        stalls
            .as_ref()
            .and_then(|stalls| stalls.get(&community).copied())
    });
    if let Some(stall) = stall {
        tokio::time::sleep(stall).await;
    }
}

/// Test hook: a community listed here has its group member reads held until
/// the gate is notified, then failed, so a test can observe what the matcher
/// does while a read is outstanding, and when one fails.
#[cfg(test)]
static GROUP_READ_GATES: std::sync::Mutex<
    Option<HashMap<buzz_core::CommunityId, Arc<tokio::sync::Notify>>>,
> = std::sync::Mutex::new(None);

/// The members of the groups `jobs` tag, at most
/// [`MENTIONED_GROUP_READ_CAP`] per group. The same statement checks that each
/// is a group that still exists, not whether it is mentionable now. One read
/// serves the whole batch, within [`GROUP_READ_DEADLINE`]; the group stage is a
/// single serial loop, so no other group read runs beside it on this pod.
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
        .mentioned_group_members_capped(
            Scope::Channels(community, groups),
            &received,
            MENTIONED_GROUP_READ_CAP,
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
/// existed. With groups: also every member of an existing group it tags
/// with `g`, as if the author had tagged them one by one (never the author
/// for a group).
///
/// Matching reads this set rather than a copy of the event with one `p` tag
/// per member, so `#p` filters and `p_tags_max` cost a set lookup each. A
/// group is read only up to [`MENTIONED_GROUP_READ_CAP`] members, which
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
            if members.len() as i64 >= MENTIONED_GROUP_READ_CAP {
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

/// The most channel members and mentioned people whose leases are looked up
/// one by one, about four buffers each. Past this, one read of every lease in
/// a community of thousands costs less. It also bounds what a sender's `p`
/// tags can add to the read.
const MAX_LEASE_AUTHORS: usize = 1_000;

/// The lease authors `batch` can wake, or `None` to read everyone's leases.
/// They are the `members` of its channels, plus the people mentioned in a
/// listed channel, the only place a mention reaches a non-member. `None` when
/// that leaves someone out (an event with no channel, or a group tag in a
/// listed channel while groups are on) or names more than
/// [`MAX_LEASE_AUTHORS`].
fn wakeable_authors(
    batch: &buzz_db::push::ClaimedMatchBatch,
    members: &[(uuid::Uuid, Vec<u8>)],
    listed: &HashSet<uuid::Uuid>,
    groups_enabled: bool,
) -> Option<Vec<Vec<u8>>> {
    let mut authors: HashSet<Vec<u8>> = members.iter().map(|(_, author)| author.clone()).collect();
    for job in &batch.jobs {
        if !listed.contains(&job.event.channel_id?) {
            continue;
        }
        if groups_enabled
            && !crate::handlers::groups::mentioned_groups_lenient(&job.event).is_empty()
        {
            return None;
        }
        for reader in mentioned_readers(&job.event.event) {
            // Matching compares lowercase hex, so nothing else can match.
            if !buzz_core::membership_authority::is_lower_hex_key(reader) {
                continue;
            }
            authors.extend(hex::decode(reader).ok());
            if authors.len() > MAX_LEASE_AUTHORS {
                return None;
            }
        }
    }
    Some(authors.into_iter().collect())
}

/// Load what one batch's jobs share. The channels' members come first, so the
/// leases read are only those the batch could wake, not the whole community's.
/// Channels with more than [`MAX_LEASE_AUTHORS`] members take the opposite
/// order: every lease, then which of their authors are members.
async fn load_match_context(
    state: &AppState,
    batch: &buzz_db::push::ClaimedMatchBatch,
) -> anyhow::Result<MatchContext> {
    let mut channels: Vec<uuid::Uuid> = batch
        .jobs
        .iter()
        .filter_map(|job| job.event.channel_id)
        .collect();
    channels.sort_unstable();
    channels.dedup();
    let members = state
        .db
        .active_members_up_to(
            Scope::Channels(batch.community, channels.to_vec()),
            MAX_LEASE_AUTHORS,
        )
        .await?;
    let listed = state
        .db
        .listed_channels_among(Scope::Channels(batch.community, channels.to_vec()))
        .await?
        .into_iter()
        .collect();
    let groups_enabled = state.config.mentionable_groups;
    let authors = members
        .as_deref()
        .and_then(|members| wakeable_authors(batch, members, &listed, groups_enabled));
    let leases = state
        .db
        .active_push_match_leases(Scope::Community(batch.community), authors.as_deref())
        .await?;
    let members = match members {
        Some(members) => members,
        None => {
            let mut authors: Vec<Vec<u8>> =
                leases.iter().map(|lease| lease.author.clone()).collect();
            authors.sort_unstable();
            authors.dedup();
            state
                .db
                .membership_pairs(
                    Scope::Channels(batch.community, channels.to_vec()),
                    &authors,
                )
                .await?
        }
    };
    let named_only = NamedOnlyChannels::from_typed(
        state
            .db
            .named_only_channels_among(Scope::Channels(batch.community, channels.to_vec()))
            .await?,
    );
    Ok(MatchContext {
        skip_agents_only: state.config.push_skip_agents_only_enabled,
        leases,
        memberships: members.into_iter().collect(),
        named_only,
        listed,
        groups_enabled,
    })
}

/// Release a batch for retry because its shared context did not load. No job
/// was evaluated, so the whole batch goes back; jobs that keep failing are
/// reaped by the periodic sweep once their attempts are exhausted.
async fn load_context_or_release(
    state: &AppState,
    batch: &buzz_db::push::ClaimedMatchBatch,
) -> Option<MatchContext> {
    let community = batch.community;
    match load_match_context(state, batch).await {
        Ok(context) => Some(context),
        Err(e) => {
            warn!(%community, "push match context load failed: {e}");
            metrics::counter!("buzz_push_match_jobs_total", "result" => "context_error")
                .increment(batch.jobs.len() as u64);
            let ids: Vec<Vec<u8>> = batch.jobs.iter().map(job_id).collect();
            retry_jobs(state, batch, &ids).await;
            None
        }
    }
}

fn job_id(job: &buzz_db::push::BatchedMatch) -> Vec<u8> {
    job.event.event.id.as_bytes().to_vec()
}

fn last_attempt(job: &buzz_db::push::BatchedMatch) -> bool {
    job.attempt >= buzz_db::push::MAX_MATCH_ATTEMPTS
}

async fn retry_jobs(state: &AppState, batch: &buzz_db::push::ClaimedMatchBatch, ids: &[Vec<u8>]) {
    if let Err(e) = state
        .db
        .retry_push_match_batch(
            Scope::Community(batch.community),
            batch.claim_id,
            ids,
            Utc::now() + TimeDelta::seconds(2),
        )
        .await
    {
        warn!(community=%batch.community, "push match batch retry failed: {e}");
    }
}

async fn complete_jobs(
    state: &AppState,
    batch: &buzz_db::push::ClaimedMatchBatch,
    ids: &[Vec<u8>],
) {
    if let Err(e) = state
        .db
        .complete_push_match_batch(Scope::Community(batch.community), batch.claim_id, ids)
        .await
    {
        warn!(community=%batch.community, "push match batch completion failed: {e}");
    }
}

fn record_match_queue_seconds(job: &buzz_db::push::BatchedMatch) {
    let seconds = Utc::now()
        .signed_duration_since(job.event.received_at)
        .num_milliseconds()
        .max(0) as f64
        / 1_000.0;
    metrics::histogram!("buzz_push_match_queue_seconds").record(seconds);
}

/// The ordinary stage: match one claimed batch on the leases that do not wait
/// on a group, so an ordinary alert never waits on a group read.
///
/// The pass's wakes, and what becomes of each job, commit in one transaction:
/// a job nothing waits on is deleted, and a job that an opted-in lease still
/// waits on (a `g` tag push reads, the switch on, a lease that opted in and
/// could be woken by it) is released for the group stage with its ordinary
/// pass recorded as done, even if it matched nothing. A job reclaimed after
/// this matcher is cancelled therefore never matches the ordinary leases a
/// second time: either nothing committed, or the pass is recorded. A job's
/// final attempt is not handed off (the group stage cannot claim it): every
/// lease matches on literal `p` tags and the job is finished. This stage never
/// reads group members.
///
/// Returns whether a handoff to the group stage committed.
async fn process_match_batch(state: &AppState, batch: buzz_db::push::ClaimedMatchBatch) -> bool {
    let community = batch.community;
    let Some(context) = load_context_or_release(state, &batch).await else {
        return false;
    };
    let mut completed = Vec::new();
    let mut retry = Vec::new();
    // Jobs whose ordinary pass produced a result, with whether it owes wakes.
    let mut passed: Vec<(&buzz_db::push::BatchedMatch, bool)> = Vec::new();
    let mut wakes: Vec<buzz_db::push::WakeRequest> = Vec::new();
    for job in &batch.jobs {
        record_match_queue_seconds(job);
        // The final attempt cannot hand off: the group stage claims only
        // rows below the attempt limit, so a released job would be reaped
        // unmatched. Every lease matches on literal `p` tags here instead.
        let pass = if last_attempt(job) {
            Pass::Literal
        } else {
            Pass::Ordinary
        };
        match match_job(job, &context, pass) {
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
                    completed.push(job_id(job));
                } else {
                    retry.push(job_id(job));
                }
            }
        }
    }
    // One transaction for every ordinary wake in the batch (T2b) and the fate
    // of the jobs that produced them. Only a failed transaction sends them
    // back for an idempotent rematch (the outbox dedup key absorbs any wakes
    // that did commit).
    let (to_group, finished): (Vec<_>, Vec<_>) = passed
        .iter()
        .map(|(job, _)| *job)
        .partition(|job| needs_group_pass(job, &context));
    let to_group: Vec<Vec<u8>> = to_group.into_iter().map(job_id).collect();
    let finished_ids: Vec<Vec<u8>> = finished.into_iter().map(job_id).collect();
    let settled = buzz_db::push::SettledJobs {
        claim_id: batch.claim_id,
        to_group: &to_group,
        finished: &finished_ids,
    };
    let enqueued = enqueue_wakes(state, community, &wakes, &settled).await;
    let committed = enqueued.is_some();
    // The rows the release actually updated: a claim lost on every job commits
    // an empty handoff, which must not wake the group loop.
    let handed_off = enqueued == Some(true);
    if committed {
        for (job, matched) in passed {
            let result = if to_group.contains(&job_id(job)) {
                "handed_to_group"
            } else if matched {
                "matched"
            } else {
                "unmatched"
            };
            metrics::counter!("buzz_push_match_jobs_total", "result" => result).increment(1);
        }
    } else {
        for (job, _) in passed {
            if last_attempt(job) {
                completed.push(job_id(job));
            } else {
                retry.push(job_id(job));
            }
        }
    }
    complete_jobs(state, &batch, &completed).await;
    retry_jobs(state, &batch, &retry).await;
    handed_off
}

/// The group stage: match the jobs the ordinary stage handed off, on the
/// leases that wait on a group, one batch at a time per pod.
///
/// With the switch on, it reads the groups' members once for the batch,
/// within [`GROUP_READ_DEADLINE`], and matches those leases as if the author
/// had tagged each member. Whenever the leases cannot get that pass, because
/// the read failed or timed out or because the switch is off on this pod,
/// they are matched on literal `p` tags at once, so a direct mention is never
/// held back, and the job is retried for the group pass alone. That retry is
/// bounded, and the last attempt, like a pod with the switch off, is final:
/// the literal match is what the lease gets. The outbox dedupes a group match
/// of the same lease and event.
async fn process_group_batch(state: &AppState, batch: buzz_db::push::ClaimedMatchBatch) {
    let community = batch.community;
    let Some(context) = load_context_or_release(state, &batch).await else {
        return;
    };
    let mut completed = Vec::new();
    let mut retry = Vec::new();
    let mut waiting: Vec<&buzz_db::push::BatchedMatch> = Vec::new();
    for job in &batch.jobs {
        record_match_queue_seconds(job);
        if waits_for_group_pass(job, &context) {
            waiting.push(job);
        } else {
            // No lease waits any more (a lease since replaced or left).
            metrics::counter!("buzz_push_match_jobs_total", "result" => "unmatched").increment(1);
            completed.push(job_id(job));
        }
    }
    if !waiting.is_empty() {
        let members = if context.groups_enabled {
            match group_members_for_jobs(state, community, &waiting).await {
                Ok(members) => Some(members),
                Err(e) => {
                    warn!(%community, "push group member read failed: {e}");
                    None
                }
            }
        } else {
            None
        };
        // Whether the group pass still can run here later: the switch is on
        // and the read failed. With the switch off, the literal match is final.
        let deferred = context.groups_enabled && members.is_none();
        let mut wakes = Vec::new();
        let mut owing = Vec::new();
        for job in waiting {
            match match_job(job, &context, Pass::Group(members.as_ref())) {
                Ok(owed) => {
                    owing.push((job, !owed.is_empty()));
                    wakes.extend(owed);
                }
                Err(e) => {
                    metrics::counter!("buzz_push_match_jobs_total", "result" => "error")
                        .increment(1);
                    warn!(event_id=%job.event.event.id, attempt=job.attempt, "push match failed: {e}");
                    if last_attempt(job) {
                        completed.push(job_id(job));
                    } else {
                        retry.push(job_id(job));
                    }
                }
            }
        }
        // Fenced like the ordinary stage: a wake is inserted only while this
        // batch's claim still holds its job. Nothing is settled here; the
        // completions below are fenced by the same claim.
        let fence = buzz_db::push::SettledJobs {
            claim_id: batch.claim_id,
            to_group: &[],
            finished: &[],
        };
        let enqueued = enqueue_wakes(state, community, &wakes, &fence)
            .await
            .is_some();
        for (job, owed) in owing {
            if (deferred || (owed && !enqueued)) && !last_attempt(job) {
                if deferred {
                    metrics::counter!("buzz_push_match_jobs_total", "result" => "group_deferred")
                        .increment(1);
                }
                retry.push(job_id(job));
            } else {
                let result = if owed { "matched" } else { "unmatched" };
                metrics::counter!("buzz_push_match_jobs_total", "result" => result).increment(1);
                completed.push(job_id(job));
            }
        }
    }
    complete_jobs(state, &batch, &completed).await;
    retry_jobs(state, &batch, &retry).await;
}

/// Enqueue `wakes` in one transaction and, in the same one, verify the claim
/// on the jobs they belong to and settle the ones in `settled`. InactiveLease,
/// ClaimLost and Duplicate outcomes are per-request non-errors. `None` means
/// the transaction failed; `Some(handed_off)` means it committed, and whether
/// it released at least one job to the group stage.
async fn enqueue_wakes(
    state: &AppState,
    community: buzz_core::CommunityId,
    wakes: &[buzz_db::push::WakeRequest],
    settled: &buzz_db::push::SettledJobs<'_>,
) -> Option<bool> {
    if wakes.is_empty() && settled.to_group.is_empty() && settled.finished.is_empty() {
        return Some(false);
    }
    let result = state
        .db
        .enqueue_push_wakes_settling(Scope::Community(community), wakes, settled)
        .await;
    match result {
        Ok(settled) => {
            for outcome in settled.outcomes {
                let result = match outcome {
                    buzz_db::push::EnqueueWakeOutcome::Enqueued(_) => "enqueued",
                    buzz_db::push::EnqueueWakeOutcome::Duplicate(_) => "duplicate",
                    buzz_db::push::EnqueueWakeOutcome::InactiveLease => "inactive_lease",
                    buzz_db::push::EnqueueWakeOutcome::ClaimLost => "claim_lost",
                };
                metrics::counter!("buzz_push_wakes_total", "result" => result).increment(1);
            }
            Some(settled.handed_off)
        }
        Err(e) => {
            metrics::counter!("buzz_push_wake_enqueue_errors_total").increment(1);
            warn!(%community, "push wake batch enqueue failed: {e}");
            None
        }
    }
}

/// Which leases a matching pass reads, and as whom they see the mentions.
#[derive(Clone, Copy)]
enum Pass<'a> {
    /// Every lease that does not defer to the group stage, on literal `p`
    /// tags. Without the switch no lease defers.
    Ordinary,
    /// The leases that wait on a group. With the members of the groups the
    /// job tags, each member counts as `p`-tagged; with `None` (the read
    /// failed, or the switch is off on this pod), only literal `p` tags count.
    Group(Option<&'a GroupMembers>),
    /// Every lease, on literal `p` tags: the ordinary pass of a job's final
    /// attempt, which cannot hand anything to the group stage.
    Literal,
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

/// Whether `lease` waits on a group for a job: the job tags a group push
/// reads (`tags_groups`), the lease opted in, and a group could wake its
/// author: they are in the channel, or it is listed. An opted-in outsider in
/// a DM or private channel waits for nothing. It does not read the relay's
/// switch: a pod with the switch off still runs the literal match for the
/// leases a pod with it on deferred.
fn waits_on_group(
    job: &buzz_db::push::BatchedMatch,
    context: &MatchContext,
    lease: &buzz_db::push::MatchLease,
    tags_groups: bool,
    listed: bool,
) -> bool {
    tags_groups && lease.groups && (listed || job_member(job, context, lease))
}

/// Whether some authorized lease waits on a group for `job`. When none does,
/// the group stage has nothing to do for it.
fn waits_for_group_pass(job: &buzz_db::push::BatchedMatch, context: &MatchContext) -> bool {
    let tags_groups = !crate::handlers::groups::mentioned_groups_lenient(&job.event).is_empty();
    let listed = job_listed(job, context);
    context.leases.iter().any(|lease| {
        waits_on_group(job, context, lease, tags_groups, listed)
            && reader_authorized_for_event(&job.event.event, &hex::encode(&lease.author))
    })
}

/// Whether the ordinary stage hands `job` to the group stage: the switch is
/// on, some lease waits on a group, and this is not the job's final attempt
/// (the group stage cannot claim it after that). Off, nothing is deferred, as
/// before groups existed.
fn needs_group_pass(job: &buzz_db::push::BatchedMatch, context: &MatchContext) -> bool {
    context.groups_enabled && !last_attempt(job) && waits_for_group_pass(job, context)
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
    // groups the event tags as `p`-tagged for every mention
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
    let recipients = grouped.as_ref().unwrap_or(&literal);
    // Only remove wakes. A mention never bypasses membership, filters,
    // ignore rules or the subscription's p-tag limit. In the group pass a
    // mention of the lease author's group counts, as it does for those rules.
    let event = &job.event.event;
    let agents_only = context.skip_agents_only && !buzz_core::attention::earns_attention(event);
    let title = agents_only && is_thread_title(event.kind.as_u16(), &event.tags);
    let tagged: HashSet<_> = if agents_only && !title {
        recipients
            .readers
            .iter()
            .map(|key| key.to_ascii_lowercase())
            .collect()
    } else {
        HashSet::new()
    };
    let listed = job_listed(job, context);
    for lease in &context.leases {
        let author_hex = hex::encode(&lease.author);
        if !reader_authorized_for_event(&job.event.event, &author_hex) {
            continue;
        }
        // The two passes split the leases between them: a lease belongs to
        // exactly one. The ordinary pass leaves a waiting lease to the group
        // stage only when the switch is on, which is when that stage gets the
        // job.
        let waits = waits_on_group(job, context, lease, tags_groups, listed);
        let skip = match pass {
            Pass::Ordinary => context.groups_enabled && waits,
            Pass::Group(_) => !waits,
            Pass::Literal => false,
        };
        if skip {
            continue;
        }
        let member = job_member(job, context, lease);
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
        if agents_only && lease.skip_aware && (title || !tagged.contains(&author_hex)) {
            continue;
        }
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
    kind == 9 && one_claim && buzz_core::nip10::parse_thread_markers(tags).reply.is_none()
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

pub(crate) fn push_admission(state: &AppState) -> buzz_db::operator_listener::DeliveryAdmission {
    buzz_db::operator_listener::DeliveryAdmission {
        require_membership: state.config.require_relay_membership,
        allow_owner_membership: state.config.allow_nip_oa_auth,
        require_allowlist: state.config.pubkey_allowlist_enabled,
    }
}

/// Send-time authorization for every wake class: the lease author still
/// passes the connection gate, and a channel wake still passes the channel
/// rule.
async fn wake_authorized(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
) -> buzz_db::Result<bool> {
    let admission = push_admission(state);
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
    #[cfg(test)]
    stall_group_check(wake.community).await;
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

/// Fail a wake that must not be sent. A claim that has expired is not ours to
/// fail: the wake is left `sending` for another worker to reclaim and decide
/// again, so a slow check can never turn a deliverable wake into a failed one.
async fn suppress_unsent(state: &AppState, wake: &buzz_db::push::ClaimedWake) {
    let outcome = match state
        .db
        .suppress_unsent_push_wake(Scope::Community(wake.community), wake.id, wake.claim_id)
        .await
    {
        Ok(true) => "suppressed",
        Ok(false) => "claim_expired",
        Err(e) => {
            warn!(wake=%wake.id, "push suppression failed: {e}");
            "worker_error"
        }
    };
    record_delivery(outcome);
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
            suppress_unsent(state, &claimed).await;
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
            suppress_unsent(state, &outcome).await;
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
            suppress_unsent(state, &outcome).await;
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
            suppress_unsent(state, &outcome).await;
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
    fn agents_only_match_respects_each_installation_and_real_mentions() {
        let reader = nostr::Keys::generate().public_key();
        let channel = uuid::Uuid::new_v4();
        let lease = |id: &str, skip_aware| buzz_db::push::MatchLease {
            author: reader.to_bytes().to_vec(),
            installation_id: id.to_owned(),
            generation: 1,
            subscriptions: serde_json::json!([{"filter":{"kinds":[9]}, "class":"default"}]),
            expires_at: Utc::now().timestamp() + 3600,
            skip_aware,
            groups: false,
        };
        let mut context = MatchContext {
            skip_agents_only: true,
            groups_enabled: false,
            leases: vec![lease("phone", true), lease("tablet", false)],
            memberships: [(channel, reader.to_bytes().to_vec())]
                .into_iter()
                .collect(),
            named_only: NamedOnlyChannels::default(),
            listed: Default::default(),
        };
        let wakes = |ctx: &MatchContext, tags: &[&[&str]]| {
            let job = channel_job(channel, tags);
            match_plain(&job, ctx)
                .unwrap()
                .into_iter()
                .map(|w| w.installation_id)
                .collect::<Vec<_>>()
        };
        let agents: &[&str] = &["audience", "agents"];
        let me = reader.to_hex();
        let other = nostr::Keys::generate().public_key().to_hex();
        let mention: &[&str] = &["p", &me];
        let title: &[&str] = &["thread-title", "1"];
        assert_eq!(wakes(&context, &[]), ["phone", "tablet"]);
        assert_eq!(wakes(&context, &[agents]), ["tablet"]);
        assert_eq!(wakes(&context, &[agents, &["p", &other]]), ["tablet"]);
        assert_eq!(wakes(&context, &[agents, mention]), ["phone", "tablet"]);
        assert_eq!(
            wakes(&context, &[agents, &["p", &me.to_ascii_uppercase()]]),
            ["phone", "tablet"]
        );
        assert_eq!(wakes(&context, &[agents, mention, title]), ["tablet"]);
        assert_eq!(
            wakes(
                &context,
                &[agents, mention, title, &["e", "bad", "", "reply"]]
            ),
            ["tablet"]
        );
        let root = "ab".repeat(32);
        assert_eq!(
            wakes(
                &context,
                &[agents, mention, title, &["e", &root, "", "reply"]]
            ),
            ["phone", "tablet"]
        );
        assert_eq!(
            wakes(
                &context,
                &[agents, &["buzz:workflow", "true"], &["p", &me, "", "owner"]]
            ),
            ["tablet"]
        );
        context.skip_agents_only = false;
        assert_eq!(wakes(&context, &[agents, title]), ["phone", "tablet"]);
    }

    fn channel_job(channel: uuid::Uuid, tags: &[&[&str]]) -> buzz_db::push::BatchedMatch {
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
        }
    }

    /// The leases read for a batch: its channels' members, and mentioned
    /// people only where a mention reaches a non-member.
    /// Mutations: drop the listed check, the switch, the key check or the
    /// limit, or stop returning `None` for a group or a missing channel → RED.
    #[test]
    fn wakeable_authors_are_bounded_and_leave_nobody_out() {
        let (listed, private) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let member = vec![7_u8; 32];
        let person = |i: usize| format!("{i:064x}");
        let group = uuid::Uuid::new_v4().to_string();
        let authors = |jobs: Vec<buzz_db::push::BatchedMatch>, groups_enabled: bool| {
            let batch = buzz_db::push::ClaimedMatchBatch {
                community: buzz_core::CommunityId::from_uuid(uuid::Uuid::new_v4()),
                claim_id: uuid::Uuid::new_v4(),
                jobs,
            };
            wakeable_authors(
                &batch,
                &[(private, member.clone())],
                &[listed].into_iter().collect(),
                groups_enabled,
            )
            .map(|mut authors| {
                authors.sort();
                authors
            })
        };
        let me = person(1);
        let mentioned = hex::decode(&me).unwrap();
        let mention: &[&str] = &["p", &me];
        let tagged: &[&str] = &["g", &group];

        assert_eq!(
            authors(vec![channel_job(listed, &[mention])], true),
            Some(vec![mentioned.clone(), member.clone()])
        );
        assert_eq!(
            authors(vec![channel_job(private, &[mention, tagged])], true),
            Some(vec![member.clone()]),
            "a private channel wakes only its members"
        );
        let malformed: &[&[&str]] = &[&["p", "abcdef"], &["p", &"AB".repeat(32)], &["p", ""]];
        assert_eq!(
            authors(vec![channel_job(listed, malformed)], true),
            Some(vec![member.clone()]),
            "a value no lease author can equal"
        );

        assert_eq!(authors(vec![channel_job(listed, &[tagged])], true), None);
        assert_eq!(
            authors(vec![channel_job(listed, &[mention, tagged])], false),
            Some(vec![mentioned, member.clone()]),
            "with groups off, a group tag wakes nobody"
        );
        let mut global = channel_job(listed, &[]);
        global.event.channel_id = None;
        assert_eq!(
            authors(vec![channel_job(private, &[]), global], false),
            None
        );

        // The member is one of them. The limit counts the whole batch.
        let crowd = |people: std::ops::RangeInclusive<usize>| {
            let people: Vec<String> = people.map(person).collect();
            let tags: Vec<[&str; 2]> = people.iter().map(|key| ["p", key.as_str()]).collect();
            let tags: Vec<&[&str]> = tags.iter().map(|tag| tag.as_slice()).collect();
            channel_job(listed, &tags)
        };
        let half = MAX_LEASE_AUTHORS / 2;
        let at_limit = vec![crowd(1..=half), crowd(half + 1..=MAX_LEASE_AUTHORS - 1)];
        assert_eq!(
            authors(at_limit, false).map(|authors| authors.len()),
            Some(MAX_LEASE_AUTHORS)
        );
        let over = vec![crowd(1..=half), crowd(half + 1..=MAX_LEASE_AUTHORS)];
        assert_eq!(authors(over, false), None);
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
            skip_agents_only: false,
            leases: vec![buzz_db::push::MatchLease {
                skip_aware: false,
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
                skip_aware: false,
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
            skip_agents_only: false,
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
                skip_agents_only: false,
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
            skip_agents_only: false,
            leases: vec![buzz_db::push::MatchLease {
                skip_aware: false,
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
        while (full.len() as i64) < MENTIONED_GROUP_READ_CAP {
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
            skip_aware: false,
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
            skip_agents_only: false,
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

    /// A member of a group the event tags with `g` counts as
    /// `p`-tagged: their `#p` lease matches, the non-member exception lets
    /// them wake in a listed channel, and the deduplicated union of `p`
    /// tags and the group members it read is what
    /// `p_tags_max` compares, and an ignore filter's `#p` sees group
    /// members as it sees `p` tags. A `g` naming a
    /// group with no members in the context (not a group, unknown or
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
            skip_agents_only: false,
            leases: vec![buzz_db::push::MatchLease {
                skip_aware: false,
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

        // A group mention satisfies #p and exempts an agents-only message
        // from the installation's skip policy, as a direct mention does. A
        // group the reader is not in does neither, and an agents-only title
        // stays quiet. Mutation: build `tagged` from `literal` alone -> RED.
        let mut both = context(mine.clone(), Some(private));
        both.skip_agents_only = true;
        both.leases[0].skip_aware = true;
        let agents: &[&str] = &["audience", "agents"];
        let direct: &[&str] = &["p", &me];
        let quiet_tag: &[&str] = &["g", &quiet_id];
        let title: &[&str] = &["thread-title", "1"];
        for (tags, ordinary, grouped) in [
            (vec![team_tag], 0, 1),
            (vec![agents, team_tag], 0, 1),
            (vec![agents, quiet_tag], 0, 0),
            (vec![agents, team_tag, title], 0, 0),
            (vec![agents, team_tag, direct], 0, 1),
            (vec![agents, direct], 1, 0),
        ] {
            let mut job = channel_job(private, &tags);
            job.event.received_at = received;
            assert_eq!(
                match_job(&job, &both, Pass::Ordinary).unwrap().len(),
                ordinary,
                "{tags:?}"
            );
            assert_eq!(
                match_job(&job, &both, Pass::Group(Some(&members)))
                    .unwrap()
                    .len(),
                grouped,
                "{tags:?}"
            );
        }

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
        needs_group_pass, GroupMembers, MatchContext, GROUP_READ_GATES,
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

    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn encrypted_leases_require_both_skip_opt_ins() {
        use crate::handlers::{
            group_state_postgres_tests::{create_channel, http_auth},
            ingest::ingest_event,
            push_lease,
        };
        use nostr::nips::nip44;

        let mut state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let config = Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().config);
        config.push_enabled = true;
        config.mentionable_groups = true;
        config.push_executor_key_id = "key".into();
        config.relay_url = "wss://relay.example".into();
        let host = format!("push-skip-{}.local", uuid::Uuid::new_v4().simple());
        let community = state
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .unwrap()
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let member = nostr::Keys::generate();
        let channel = create_channel(&state, &tenant, &member, &[]).await;
        let now = nostr::Timestamp::now().as_secs() as i64;
        let executor = state.relay_keypair.public_key();
        let signed_lease = |install: &str,
                            version: u64,
                            generation: u64,
                            aware: bool,
                            groups: bool| {
            let mut body = serde_json::json!({
                "v": version, "origin": format!("wss://{host}"), "generation": generation,
                "active": true, "transport": "apns", "endpoint": install,
                "subscriptions": [{"filter":{"kinds":[9],"#h":[channel.to_string()]},"class":"default"}]
            });
            if groups {
                body["subscriptions"][0]["groups"] = true.into();
                body["subscriptions"][0]["suppress"] = serde_json::json!({"p_tags_max":20});
            }
            if aware {
                body["skip_aware"] = true.into();
            }
            let ciphertext = nip44::encrypt(
                member.secret_key(),
                &executor,
                body.to_string(),
                nip44::Version::V2,
            )
            .unwrap();
            EventBuilder::new(Kind::Custom(push_lease::KIND_PUSH_LEASE as u16), ciphertext)
                .tag(Tag::parse(["d", install]).unwrap())
                .tag(Tag::parse(["exec", "key"]).unwrap())
                .tag(Tag::parse(["expiration", &(now + 3600).to_string()]).unwrap())
                .custom_created_at(nostr::Timestamp::from_secs(now as u64 + generation - 3))
                .sign_with_keys(&member)
                .unwrap()
        };
        for lease in [
            signed_lease("phone", 2, 1, true, true),
            signed_lease("tablet", 1, 1, false, false),
        ] {
            assert_eq!(
                push_lease::accept(&tenant, &state, &lease, now)
                    .await
                    .unwrap(),
                buzz_db::push::AcceptLeaseOutcome::Accepted
            );
        }
        let event = EventBuilder::new(Kind::Custom(9), "hello")
            .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
            .tag(Tag::parse(["audience", "agents"]).unwrap())
            .sign_with_keys(&member)
            .unwrap();
        let id = event.id;
        ingest_event(&state, &tenant, event, http_auth(&member))
            .await
            .unwrap();
        let stored = state
            .db
            .get_event_by_id(Scope::Community(community), id.as_bytes())
            .await
            .unwrap()
            .unwrap();
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs: vec![buzz_db::push::BatchedMatch {
                event: stored,
                attempt: 1,
            }],
        };
        let phone_opt_in = |context: &super::MatchContext| {
            let phone = context
                .leases
                .iter()
                .find(|lease| lease.installation_id == "phone")
                .unwrap();
            assert!(phone.subscriptions[0].get("groups").is_none());
            (phone.generation, phone.skip_aware, phone.groups)
        };
        for (enabled, expected) in [(true, vec!["tablet"]), (false, vec!["phone", "tablet"])] {
            // Dispatch for the ingested event can still hold `state`, so
            // configure a copy instead of requiring sole ownership.
            let mut configured = crate::state::AppState::clone(&state);
            Arc::make_mut(&mut configured.config).push_skip_agents_only_enabled = enabled;
            let context = load_match_context(&configured, &batch).await.unwrap();
            assert_eq!(phone_opt_in(&context), (1, true, true));
            let mut installs: Vec<_> = match_both(&batch.jobs[0], &context, &GroupMembers::new())
                .unwrap()
                .into_iter()
                .map(|wake| wake.installation_id)
                .collect();
            installs.sort();
            assert_eq!(installs, expected, "skip enabled = {enabled}");
        }
        for (generation, aware, groups) in [(2, false, true), (3, true, false)] {
            let renewal = signed_lease("phone", 2, generation, aware, groups);
            assert_eq!(
                push_lease::accept(&tenant, &state, &renewal, now)
                    .await
                    .unwrap(),
                buzz_db::push::AcceptLeaseOutcome::Accepted
            );
            let renewed = load_match_context(&state, &batch).await.unwrap();
            assert_eq!(phone_opt_in(&renewed), (generation as i64, aware, groups));
        }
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
                        skip_aware: false,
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
                        skip_aware: false,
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
    /// the mention check at delivery → RED (the plain message delivers); drop
    /// the mentioned readers from `wakeable_authors`, or make it return `None`
    /// always or never → RED.
    /// A channel with more members than are looked up one by one still wakes
    /// them. Mutation: load no memberships for it → RED.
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
                    skip_aware: false,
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
            });
        }
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs,
        };
        // The batch reads the leases it could wake: the mentioned outsider's,
        // not a stranger's, unless an event could wake anyone.
        let stranger = nostr::Keys::generate().public_key().to_bytes();
        sqlx::query(
            "INSERT INTO push_leases SELECT (jsonb_populate_record(l, jsonb_build_object( \
                 'author', $2::bytea, 'source_event_id', $2::bytea))).* \
             FROM push_leases l WHERE community_id = $1",
        )
        .bind(community.as_uuid())
        .bind(stranger.as_slice())
        .execute(state.db.pool())
        .await
        .expect("a stranger's lease");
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
        assert_eq!(
            context.leases.iter().map(|l| &l.author).collect::<Vec<_>>(),
            vec![&outsider_bytes],
            "a stranger's lease is not read"
        );
        let mut global = batch.clone();
        global.jobs[1].event.channel_id = None;
        let (context, _) = context_and_members(&state, &global).await;
        assert_eq!(
            context.leases.len(),
            2,
            "an event with no channel reads all"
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

        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey) \
             SELECT $1, $2, sha256(convert_to('large-' || i, 'UTF8')) \
             FROM generate_series(1, $3) AS i UNION ALL SELECT $1, $2, $4",
        )
        .bind(community.as_uuid())
        .bind(private)
        .bind(super::MAX_LEASE_AUTHORS as i32)
        .bind(&outsider_bytes)
        .execute(state.db.pool())
        .await
        .expect("a large channel");
        let (context, members) = context_and_members(&state, &batch).await;
        let woken: Vec<usize> = batch
            .jobs
            .iter()
            .map(|job| match_both(job, &context, &members).expect("match").len())
            .collect();
        assert_eq!(woken, vec![0, 0, 1, 0, 0], "a large channel's member");
    }

    /// Real rows, a group of thousands: matching reads at most
    /// `MENTIONED_GROUP_READ_CAP` members per group, never its roster. A lease that
    /// opted into groups is suppressed by the overflow; one that did not
    /// keeps today's literal matching, so a direct mention plus the group
    /// still wakes it under `p_tags_max: 1`. A group that stops taking
    /// mentions or is archived reads the same, and a deleted one has no
    /// members. The plan reads no more than the cap
    /// from channel_members per group, from the active-member index, so a
    /// group's 3,000 former members are never read.
    /// A read past its budget fails in time and leaves nothing running on
    /// the writer.
    /// Mutations: drop the per-group limit, the deleted check or the
    /// active-member index (or its predicate match), expand a lease that
    /// did not opt in, or drop both the statement_timeout and the
    /// connection close on timeout → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_large_group_is_matched_through_a_bounded_read() {
        use crate::handlers::group_state_postgres_tests::{
            create_channel, edit_channel, make_group,
        };
        use buzz_db::channel_members::MENTIONED_GROUP_READ_CAP;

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
                    .mentioned_group_members_capped(
                        Scope::Channels(community, groups),
                        &received,
                        MENTIONED_GROUP_READ_CAP,
                        super::GROUP_READ_DEADLINE,
                    )
                    .await
                    .expect("read")
            }
        };
        let rows = read(vec![team, crew]).await;
        assert_eq!(
            rows.iter().filter(|(g, ..)| *g == team).count() as i64,
            MENTIONED_GROUP_READ_CAP
        );
        assert_eq!(
            rows.iter().filter(|(g, ..)| *g == crew).count(),
            1,
            "its owner"
        );
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) {}",
            buzz_db::channel_members::MENTIONED_GROUP_MEMBERS_SQL
        )))
        .bind(community.as_uuid())
        .bind(vec![team, crew])
        .bind(MENTIONED_GROUP_READ_CAP)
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
                rows <= MENTIONED_GROUP_READ_CAP,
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
            .mentioned_group_members_capped(
                Scope::Channels(community, vec![team]),
                &[(team, read_at)],
                MENTIONED_GROUP_READ_CAP,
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
                        skip_aware: false,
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

        // A group that stops taking mentions, or is archived, keeps the ones
        // the relay accepted. A deleted group has no members.
        edit_channel(&on, &tenant, &owner, team, &[&["mentionable", "false"]])
            .await
            .expect("not mentionable");
        for column in ["archived_at", "deleted_at"] {
            assert_eq!(
                read(vec![team]).await.len() as i64,
                MENTIONED_GROUP_READ_CAP,
                "before setting {column}"
            );
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE channels SET {column} = now() WHERE community_id = $1 AND id = $2"
            )))
            .bind(community.as_uuid())
            .bind(team)
            .execute(on.db.pool())
            .await
            .expect("set the time");
        }
        assert!(read(vec![team]).await.is_empty(), "deleted");
    }

    /// Real rows, through the real join, leave and rejoin events: a group
    /// mention wakes only members whose current membership began before the
    /// relay received the message, however late the match runs. A member
    /// from before the message is woken; one who joined after it is not; one
    /// who left and rejoined after it is not (their first join predates the
    /// message, their current membership does not). A later message in the
    /// same batch wakes all three.
    /// Mutations: drop the start filter from `MENTIONED_GROUP_MEMBERS_SQL`,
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
                        skip_aware: false,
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

    /// Real rows, mixed switch: a relay with the switch off stores a message
    /// in listed stream S tagged `["g", S]` and queues the member's wake on
    /// the ordinary match. The member leaves S (a soft removal) before a relay
    /// with the switch on delivers it. S is a stream, not a group, so the
    /// `g` tag does not stand in for the membership they lost, even on an
    /// opted-in lease whose membership in S began before the message.
    /// Mutation: drop the `channel_type = 'group'` condition from
    /// `member_of_any_at_sql!` → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_stream_tagged_as_a_group_does_not_keep_a_departed_reader_woken() {
        use crate::handlers::group_state_postgres_tests::{create_channel, http_auth};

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
        let host = format!("push-stream-g-{}.local", uuid::Uuid::new_v4().simple());
        let community = on
            .db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .expect("ensure community")
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let owner = nostr::Keys::generate();
        let reader = nostr::Keys::generate();
        let stream = create_channel(&on, &tenant, &owner, &[]).await;
        assert!(!on
            .db
            .listed_channels_among(Scope::Channels(community, vec![stream]))
            .await
            .expect("listed")
            .is_empty());
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, 'member')",
        )
        .bind(community.as_uuid())
        .bind(stream)
        .bind(reader.public_key().to_bytes().to_vec())
        .execute(on.db.pool())
        .await
        .expect("join");
        let sub = serde_json::json!({"filter": {"kinds": [9]}, "class": "default",
            "groups": true, "suppress": {"p_tags_max": 20}});
        assert_eq!(
            buzz_db::push::replace_active_lease(
                on.db.pool(),
                community,
                &reader.public_key().to_bytes(),
                "phone",
                buzz_db::push::LeaseVersion {
                    source_event_id: reader.public_key().as_bytes(),
                    source_created_at: 10,
                    generation: 1,
                    expires_at: i64::MAX / 2,
                },
                buzz_db::push::ActiveLease {
                    skip_aware: false,
                    endpoint_hash: reader.public_key().as_bytes(),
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
        let event = EventBuilder::new(Kind::Custom(9), "hi")
            .tag(Tag::parse(["h", &stream.to_string()]).unwrap())
            .tag(Tag::parse(["g", &stream.to_string()]).unwrap())
            .sign_with_keys(&owner)
            .unwrap();
        let stored =
            crate::handlers::ingest::ingest_event(&off, &tenant, event.clone(), http_auth(&owner))
                .await
                .expect("ingest");
        assert!(stored.accepted, "{}", stored.message);
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs: vec![buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(event, Some(stream)),
                attempt: 1,
            }],
        };
        let (context, members) = context_and_members(&off, &batch).await;
        let wakes = match_both(&batch.jobs[0], &context, &members).expect("match");
        assert_eq!(wakes.len(), 1, "the stream member is woken at match");
        on.db
            .enqueue_push_wakes(Scope::Community(community), &wakes)
            .await
            .expect("enqueue");
        sqlx::query(
            "UPDATE channel_members SET removed_at = clock_timestamp() \
             WHERE community_id = $1 AND channel_id = $2 AND pubkey = $3",
        )
        .bind(community.as_uuid())
        .bind(stream)
        .bind(reader.public_key().to_bytes().to_vec())
        .execute(on.db.pool())
        .await
        .expect("soft removal");

        let claimed = on
            .db
            .claim_due_push_wakes(
                Scope::Community(community),
                10,
                chrono::Utc::now() + chrono::TimeDelta::seconds(60),
            )
            .await
            .expect("claim");
        assert_eq!(claimed.len(), 1);
        assert!(claimed[0].lease_groups, "the lease opted into groups");
        assert!(
            !channel_authorizes_wake(&on, &claimed[0], stream)
                .await
                .expect("revalidate"),
            "membership in a stream tagged as a group is not group membership"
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
                        skip_aware: false,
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
                    .active_push_match_leases(Scope::Community(community), None)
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
                    .active_push_match_leases(Scope::Community(community), None)
                    .await
                    .expect("leases")
            )
            .iter()
            .all(|(_, groups)| !groups),
            "a rewrite that drops the opt-in drops it for good"
        );
    }

    /// Real rows: a message in a listed channel that tags a group
    /// with `g` wakes a group member who is not in the channel, and
    /// send-time revalidation lets it through from the stored event alone,
    /// as for `p`. The group no longer taking mentions when the match runs
    /// changes nothing, so a group that was never mentionable, tagged while
    /// the switch was off, wakes its members too. With the relay's switch off,
    /// or for a stream named in a `g` tag, the `g` wakes nobody.
    /// The sender is never mentioned by their own group mention, and a
    /// channel member's wake survives their leaving the group.
    /// Mutations: read `mentionable` or drop the channel type in
    /// `MENTIONED_GROUP_MEMBERS_SQL`, drop the group expansion at match, the
    /// `g` path at delivery, the sender or switch check in `was_in_tagged_group`, the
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
        let stream = create_channel(&on, &tenant, &owner, &[]).await;
        sqlx::query(
            "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
             VALUES ($1, $2, $3, 'member')",
        )
        .bind(community.as_uuid())
        .bind(stream)
        .bind(&reader_bytes)
        .execute(on.db.pool())
        .await
        .expect("join stream");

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
                    skip_aware: false,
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
        for group in [team, quiet, stream] {
            let event = EventBuilder::new(Kind::Custom(9), "hi @team")
                .tag(Tag::parse(["h", &open.to_string()]).unwrap())
                .tag(Tag::parse(["g", &group.to_string()]).unwrap())
                .sign_with_keys(&owner)
                .unwrap();
            let id = event.id;
            // Stored with the switch off, so any channel id is accepted in a
            // `g` tag: a group that was never mentionable, or a stream.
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
            let (context, members) = context_and_members(state, batch).await;
            batch
                .jobs
                .iter()
                .map(|job| match_both(job, &context, &members).expect("match").len())
                .collect()
        }
        assert_eq!(
            woken(&on, &batch).await,
            vec![1, 1, 0],
            "a group wakes its member, mentionable or not; a stream wakes nobody"
        );
        // The group stops taking mentions between receipt and match.
        edit_channel(&on, &tenant, &owner, team, &[&["mentionable", "false"]])
            .await
            .expect("not mentionable");
        assert_eq!(
            woken(&on, &batch).await,
            vec![1, 1, 0],
            "turning the flag off does not take back a mention already received"
        );
        assert_eq!(
            woken(&off, &batch).await,
            vec![0, 0, 0],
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
                    skip_aware: false,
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

    /// A scratch database of its own, so the real matcher loops, which claim
    /// across the whole database, never touch another test's rows.
    async fn scratch_state(
        scratch: &crate::test_support::ScratchDatabase,
        groups: bool,
    ) -> Arc<crate::state::AppState> {
        let url = crate::test_support::with_database(
            &crate::test_support::database_url(),
            scratch.name(),
        );
        let base = crate::api::bridge::postgres_tests::bridge_handler_test_state_on(&url)
            .await
            .expect("scratch Postgres and Redis");
        let mut state = (*base).clone();
        let mut config = (*state.config).clone();
        config.mentionable_groups = groups;
        config.push_enabled = true;
        state.config = Arc::new(config);
        Arc::new(state)
    }

    /// The same relay with the switch changed, as another pod would be.
    fn with_switch(
        state: &Arc<crate::state::AppState>,
        groups: bool,
    ) -> Arc<crate::state::AppState> {
        let mut other = (**state).clone();
        let mut config = (*other.config).clone();
        config.mentionable_groups = groups;
        other.config = Arc::new(config);
        Arc::new(other)
    }

    async fn eventually<F, Fut>(what: &str, mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !check().await {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for: {what}"));
    }

    /// A community with an open channel, a mentionable group `team`, and
    /// three phones: `legacy` (a channel member, literal matching), and
    /// `grouper` (in `team`) and `direct`, which opted into groups and are
    /// outside the channel, which is listed.
    struct GroupWorld {
        state: Arc<crate::state::AppState>,
        tenant: buzz_core::TenantContext,
        community: buzz_core::CommunityId,
        owner: nostr::Keys,
        open: uuid::Uuid,
        team: uuid::Uuid,
        legacy: nostr::Keys,
        grouper: nostr::Keys,
        direct: nostr::Keys,
    }

    impl GroupWorld {
        async fn new(state: &Arc<crate::state::AppState>) -> Self {
            use crate::handlers::group_state_postgres_tests::{
                create_channel, edit_channel, make_group,
            };
            let host = format!("push-stages-{}.local", uuid::Uuid::new_v4().simple());
            let community = state
                .db
                .ensure_configured_community(Scope::Fleet, &host)
                .await
                .expect("ensure community")
                .id;
            let tenant = buzz_core::TenantContext::resolved(community, &host);
            let owner = nostr::Keys::generate();
            let (legacy, grouper, direct) = (
                nostr::Keys::generate(),
                nostr::Keys::generate(),
                nostr::Keys::generate(),
            );
            let open = create_channel(state, &tenant, &owner, &[]).await;
            let team = make_group(state, &tenant, &owner, &[&grouper]).await;
            edit_channel(state, &tenant, &owner, team, &[&["mentionable", "true"]])
                .await
                .expect("mentionable");
            let world = Self {
                state: state.clone(),
                tenant,
                community,
                owner,
                open,
                team,
                legacy,
                grouper,
                direct,
            };
            world.lease(&world.legacy, true, false).await;
            world.lease(&world.grouper, false, true).await;
            world.lease(&world.direct, false, true).await;
            world
        }

        async fn lease(&self, keys: &nostr::Keys, member: bool, groups: bool) {
            let pubkey = keys.public_key().to_bytes().to_vec();
            let hash = *keys.public_key().as_bytes();
            if member {
                sqlx::query(
                    "INSERT INTO channel_members (community_id, channel_id, pubkey, role) \
                     VALUES ($1, $2, $3, 'member')",
                )
                .bind(self.community.as_uuid())
                .bind(self.open)
                .bind(&pubkey)
                .execute(self.state.db.pool())
                .await
                .expect("join channel");
            }
            let sub = if groups {
                serde_json::json!({
                    "filter": {"kinds": [9], "#p": [hex::encode(&pubkey)]},
                    "class": "default", "groups": true, "suppress": {"p_tags_max": 20},
                })
            } else {
                serde_json::json!({
                    "filter": {"kinds": [9]}, "class": "default",
                    "suppress": {"p_tags_max": 20},
                })
            };
            assert_eq!(
                buzz_db::push::replace_active_lease(
                    self.state.db.pool(),
                    self.community,
                    &pubkey,
                    "phone",
                    buzz_db::push::LeaseVersion {
                        source_event_id: &hash,
                        source_created_at: 10,
                        generation: 1,
                        expires_at: i64::MAX / 2,
                    },
                    buzz_db::push::ActiveLease {
                        skip_aware: false,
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

        /// Ingest a message that tags the group and `tags`, and queue its
        /// match job.
        async fn send(&self, tags: Vec<Tag>) -> Vec<u8> {
            use crate::handlers::group_state_postgres_tests::http_auth;
            use crate::handlers::ingest::ingest_event;
            let event = EventBuilder::new(Kind::Custom(9), "hi @team")
                .tag(Tag::parse(["h", &self.open.to_string()]).unwrap())
                .tag(Tag::parse(["g", &self.team.to_string()]).unwrap())
                .tags(tags)
                .sign_with_keys(&self.owner)
                .unwrap();
            let id = event.id.as_bytes().to_vec();
            let stored = ingest_event(&self.state, &self.tenant, event, http_auth(&self.owner))
                .await
                .expect("ingest message");
            assert!(stored.accepted, "{}", stored.message);
            // The post-commit enqueue is best effort and asynchronous: queue
            // the job as the matcher would find it.
            sqlx::query(
                "INSERT INTO push_match_queue (community_id, event_id) VALUES ($1, $2) \
                 ON CONFLICT DO NOTHING",
            )
            .bind(self.community.as_uuid())
            .bind(&id)
            .execute(self.state.db.pool())
            .await
            .expect("queue the job");
            id
        }

        async fn row(&self, event_id: &[u8]) -> Option<(String, Option<bool>, i32)> {
            sqlx::query_as(
                "SELECT state, ordinary_done, attempts FROM push_match_queue \
                 WHERE community_id = $1 AND event_id = $2",
            )
            .bind(self.community.as_uuid())
            .bind(event_id)
            .fetch_optional(self.state.db.pool())
            .await
            .expect("queue row")
        }

        /// Who has a wake queued for the event, sorted.
        async fn woken(&self, event_id: &[u8]) -> Vec<Vec<u8>> {
            let mut authors: Vec<Vec<u8>> = sqlx::query_scalar(
                "SELECT author FROM push_wake_outbox WHERE community_id = $1 AND event_id = $2",
            )
            .bind(self.community.as_uuid())
            .bind(event_id)
            .fetch_all(self.state.db.pool())
            .await
            .expect("outbox");
            authors.sort();
            authors
        }

        /// Claim a stage's next batch on `state`, as its loop does, with the
        /// job due now.
        async fn claim(
            &self,
            state: &crate::state::AppState,
            stage: buzz_db::push::MatchStage,
        ) -> Option<buzz_db::push::ClaimedMatchBatch> {
            sqlx::query("UPDATE push_match_queue SET next_attempt_at = now()")
                .execute(self.state.db.pool())
                .await
                .expect("make due");
            state
                .db
                .claim_due_push_match_batch(
                    Scope::Fleet,
                    stage,
                    super::MATCH_BATCH_LIMIT,
                    chrono::Utc::now() + chrono::Duration::seconds(30),
                )
                .await
                .expect("claim")
        }

        /// Set how many attempts the job has had.
        async fn attempts(&self, event_id: &[u8], attempts: i32) {
            sqlx::query("UPDATE push_match_queue SET attempts = $3 WHERE community_id = $1 AND event_id = $2")
                .bind(self.community.as_uuid())
                .bind(event_id)
                .bind(attempts)
                .execute(self.state.db.pool())
                .await
                .expect("set attempts");
        }

        async fn outbox_rows(&self, event_id: &[u8]) -> i64 {
            sqlx::query_scalar(
                "SELECT count(*) FROM push_wake_outbox WHERE community_id = $1 AND event_id = $2",
            )
            .bind(self.community.as_uuid())
            .bind(event_id)
            .fetch_one(self.state.db.pool())
            .await
            .expect("outbox rows")
        }
    }

    fn who(keys: &[&nostr::Keys]) -> Vec<Vec<u8>> {
        let mut keys: Vec<Vec<u8>> = keys
            .iter()
            .map(|keys| keys.public_key().to_bytes().to_vec())
            .collect();
        keys.sort();
        keys
    }

    fn hold_group_reads(community: buzz_core::CommunityId) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        GROUP_READ_GATES
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(community, gate.clone());
        gate
    }

    /// Remove `community`'s gate only: tests run in parallel, and another
    /// test's worker may still be about to enter its own held read.
    fn release_group_reads(community: buzz_core::CommunityId) {
        if let Some(gates) = GROUP_READ_GATES.lock().unwrap().as_mut() {
            gates.remove(&community);
        }
    }

    /// Real matcher loops. While community A's group read is held, a message
    /// in community B is claimed and its wake queued: the ordinary loop never
    /// awaits a group read. A's job waits in the group stage, with its
    /// ordinary pass recorded, and finishes once the read does.
    /// Mutations: read the groups inside the ordinary stage, or run the two
    /// loops one after the other → RED (B's wake never arrives).
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_held_group_read_does_not_delay_another_communitys_ordinary_wakes() {
        let scratch = crate::test_support::ScratchDatabase::migrated("push_stages").await;
        let state = scratch_state(&scratch, true).await;
        let a = GroupWorld::new(&state).await;
        let b = GroupWorld::new(&state).await;
        let gate = hold_group_reads(a.community);
        let matcher = tokio::spawn(super::run_matcher(state.clone()));

        let held = a.send(vec![]).await;
        eventually("A's read is outstanding in the group stage", || async {
            a.row(&held)
                .await
                .is_some_and(|row| row.0 == "matching" && row.1 == Some(true))
        })
        .await;
        // A DM-like message in B: the ordinary loop claims and queues it.
        let other = b.send(vec![]).await;
        let legacy_b = who(&[&b.legacy]).remove(0);
        eventually("B's ordinary wake is queued", || async {
            b.woken(&other).await.contains(&legacy_b)
        })
        .await;
        assert_eq!(
            a.row(&held).await.map(|row| row.0),
            Some("matching".to_string()),
            "A's group read is still held"
        );
        assert_eq!(
            a.woken(&held).await,
            who(&[&a.legacy]),
            "A's ordinary wake is queued"
        );

        release_group_reads(a.community);
        gate.notify_one();
        eventually("A's job finishes in the group stage", || async {
            a.row(&held).await.is_none()
        })
        .await;
        assert_eq!(
            a.woken(&held).await,
            who(&[&a.legacy, &a.grouper]),
            "the group member is woken once the read succeeds"
        );
        matcher.abort();
    }

    /// Shutdown during the group read, then a reclaim after the claim
    /// expires. The ordinary pass committed before the read, so it is not
    /// matched again: a lease that appeared meanwhile (the stand-in for a
    /// mute lifted since) gets no wake, and the group member still does.
    /// Mutations: leave the ordinary pass unrecorded in the handoff
    /// transaction, or let the ordinary stage claim handed-off jobs → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_reclaim_after_a_cancelled_group_read_does_not_replay_the_ordinary_pass() {
        let scratch = crate::test_support::ScratchDatabase::migrated("push_stages").await;
        let state = scratch_state(&scratch, true).await;
        let world = GroupWorld::new(&state).await;
        let _gate = hold_group_reads(world.community);
        let matcher = tokio::spawn(super::run_matcher(state.clone()));
        let event = world.send(vec![]).await;
        eventually("the group read is outstanding", || async {
            world
                .row(&event)
                .await
                .is_some_and(|row| row.0 == "matching" && row.1 == Some(true))
        })
        .await;
        assert_eq!(world.woken(&event).await, who(&[&world.legacy]));

        // Shutdown drops the future inside the read. The claim stays leased
        // until it expires.
        matcher.abort();
        let _ = matcher.await;
        release_group_reads(world.community);
        let late = nostr::Keys::generate();
        world.lease(&late, true, false).await;
        sqlx::query("UPDATE push_match_queue SET lease_until = now() - interval '1 second'")
            .execute(state.db.pool())
            .await
            .expect("expire the claim");

        let matcher = tokio::spawn(super::run_matcher(state.clone()));
        eventually("the reclaimed job finishes", || async {
            world.row(&event).await.is_none()
        })
        .await;
        matcher.abort();
        assert_eq!(
            world.woken(&event).await,
            who(&[&world.legacy, &world.grouper]),
            "the group member is woken, and the lease that appeared since is not matched"
        );
    }

    /// Whenever an opted-in lease cannot get its group pass, it is matched on
    /// literal `p` at once and the job is retried for the group pass alone:
    /// here the read fails. The direct mention is woken on the first group
    /// attempt, and the later group success adds the group member without a
    /// second wake for the mentioned lease. A lease added between the
    /// attempts is not matched.
    /// Mutations: skip the literal match when the read failed, or write
    /// the group success's wakes with no dedupe → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_failed_group_read_wakes_a_direct_mention_at_once_and_a_retry_adds_the_group() {
        use buzz_db::push::MatchStage;
        let scratch = crate::test_support::ScratchDatabase::migrated("push_stages").await;
        let state = scratch_state(&scratch, true).await;
        let world = GroupWorld::new(&state).await;
        let direct_tag = Tag::parse(["p", &world.direct.public_key().to_hex()]).unwrap();
        let event = world.send(vec![direct_tag]).await;

        let batch = world
            .claim(&state, MatchStage::Ordinary)
            .await
            .expect("job");
        super::process_match_batch(&state, batch).await;
        assert_eq!(world.woken(&event).await, who(&[&world.legacy]));
        assert_eq!(
            world.row(&event).await,
            Some(("pending".into(), Some(true), 1)),
            "handed to the group stage with the ordinary pass recorded"
        );
        assert!(world.claim(&state, MatchStage::Ordinary).await.is_none());

        // The read fails on the first group attempt.
        let gate = hold_group_reads(world.community);
        gate.notify_one();
        let late = nostr::Keys::generate();
        world.lease(&late, true, false).await;
        let batch = world
            .claim(&state, MatchStage::Group)
            .await
            .expect("group job");
        assert_eq!(batch.jobs[0].attempt, 2);
        super::process_group_batch(&state, batch).await;
        release_group_reads(world.community);
        assert_eq!(
            world.woken(&event).await,
            who(&[&world.legacy, &world.direct]),
            "the direct mention is woken on the first attempt"
        );
        assert_eq!(
            world.row(&event).await,
            Some(("pending".into(), Some(true), 2)),
            "retried for the group pass"
        );

        // The retry's read succeeds: the group member is added, the
        // mentioned lease is not woken twice, and the later lease is not matched.
        let batch = world.claim(&state, MatchStage::Group).await.expect("retry");
        super::process_group_batch(&state, batch).await;
        assert_eq!(
            world.woken(&event).await,
            who(&[&world.legacy, &world.direct, &world.grouper])
        );
        assert_eq!(world.outbox_rows(&event).await, 3, "no double wake");
        assert_eq!(world.row(&event).await, None, "the job is done");
    }

    /// The last attempt is final: a failed read leaves the opted-in lease on
    /// its literal `p` match and the job is done, so a direct mention is
    /// never lost.
    /// Mutation: retry past the last attempt, or drop the literal match → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn the_last_group_attempt_keeps_the_literal_match_and_finishes() {
        use buzz_db::push::MatchStage;
        let scratch = crate::test_support::ScratchDatabase::migrated("push_stages").await;
        let state = scratch_state(&scratch, true).await;
        let world = GroupWorld::new(&state).await;
        let direct_tag = Tag::parse(["p", &world.direct.public_key().to_hex()]).unwrap();
        let event = world.send(vec![direct_tag]).await;
        let batch = world
            .claim(&state, MatchStage::Ordinary)
            .await
            .expect("job");
        assert!(
            super::process_match_batch(&state, batch).await,
            "a committed handoff is reported so the group loop is woken"
        );

        world
            .attempts(&event, buzz_db::push::MAX_MATCH_ATTEMPTS - 1)
            .await;
        let gate = hold_group_reads(world.community);
        gate.notify_one();
        let batch = world
            .claim(&state, MatchStage::Group)
            .await
            .expect("group job");
        assert_eq!(batch.jobs[0].attempt, buzz_db::push::MAX_MATCH_ATTEMPTS);
        super::process_group_batch(&state, batch).await;
        release_group_reads(world.community);
        assert_eq!(
            world.woken(&event).await,
            who(&[&world.legacy, &world.direct])
        );
        assert_eq!(world.row(&event).await, None, "the job is done");
    }

    /// The ordinary claim of a job's final attempt cannot hand it off: the
    /// group stage claims only rows below the attempt limit, so a released job
    /// would be reaped unmatched. The pass matches every lease on literal `p`
    /// instead, the opted-in one that a `p`+`g` message mentions included,
    /// and the job is done. The attempts are seeded before the ordinary
    /// claim, as seven failed attempts leave them.
    /// Mutation: hand the job off (or skip the deferred leases) on the final
    /// ordinary attempt → RED (no wake, the job is left for the reaper).
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn the_final_ordinary_attempt_wakes_a_direct_mention_instead_of_handing_off() {
        use buzz_db::push::MatchStage;
        let scratch = crate::test_support::ScratchDatabase::migrated("push_stages").await;
        let state = scratch_state(&scratch, true).await;
        let world = GroupWorld::new(&state).await;
        let direct_tag = Tag::parse(["p", &world.direct.public_key().to_hex()]).unwrap();
        let event = world.send(vec![direct_tag]).await;
        world
            .attempts(&event, buzz_db::push::MAX_MATCH_ATTEMPTS - 1)
            .await;
        let batch = world
            .claim(&state, MatchStage::Ordinary)
            .await
            .expect("job");
        assert_eq!(batch.jobs[0].attempt, buzz_db::push::MAX_MATCH_ATTEMPTS);
        assert!(
            !super::process_match_batch(&state, batch).await,
            "a job finished on its final attempt is not a handoff"
        );
        assert_eq!(
            world.woken(&event).await,
            who(&[&world.legacy, &world.direct]),
            "the opted-in direct mention is woken on literal `p`"
        );
        assert_eq!(world.row(&event).await, None, "the job is done");
    }

    /// A worker whose claim lapsed (another worker reclaimed the job) can
    /// still finish its group pass, but queues no wake for it: the group
    /// stage verifies its claim in the transaction that inserts wakes.
    /// Mutation: enqueue the group stage's wakes without the claim → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_group_worker_that_lost_its_claim_queues_no_wake() {
        use buzz_db::push::MatchStage;
        let scratch = crate::test_support::ScratchDatabase::migrated("push_stages").await;
        let state = scratch_state(&scratch, true).await;
        let world = GroupWorld::new(&state).await;
        let direct_tag = Tag::parse(["p", &world.direct.public_key().to_hex()]).unwrap();
        let event = world.send(vec![direct_tag]).await;
        let batch = world
            .claim(&state, MatchStage::Ordinary)
            .await
            .expect("job");
        super::process_match_batch(&state, batch).await;
        assert_eq!(world.woken(&event).await, who(&[&world.legacy]));

        let stalled = world.claim(&state, MatchStage::Group).await.expect("first");
        sqlx::query("UPDATE push_match_queue SET lease_until = now() - interval '1 second'")
            .execute(state.db.pool())
            .await
            .expect("expire the claim");
        let current = world
            .claim(&state, MatchStage::Group)
            .await
            .expect("second");
        assert_ne!(stalled.claim_id, current.claim_id);

        // The stalled worker resumes: its read succeeds, its wakes are refused.
        super::process_group_batch(&state, stalled).await;
        assert_eq!(
            world.woken(&event).await,
            who(&[&world.legacy]),
            "a worker that lost its claim queues nothing"
        );
        assert_eq!(
            world.row(&event).await.map(|row| row.0),
            Some("matching".to_string()),
            "and settles nothing of the current claim"
        );
        super::process_group_batch(&state, current).await;
        assert_eq!(
            world.woken(&event).await,
            who(&[&world.legacy, &world.direct, &world.grouper])
        );
        assert_eq!(world.row(&event).await, None);
    }

    /// The switch is off on the pod that claims a handed-off job. The
    /// deferred opted-in lease still gets its literal `p` wake, nothing the
    /// ordinary pass did is replayed (a lease added since is not matched), no
    /// group read is attempted, and the job is done rather than dropped. An
    /// ordinary pass on that pod defers nothing, as before groups existed.
    /// Mutations: skip the literal match when the switch is off, read the
    /// groups anyway, or let the ordinary pass defer with the switch off → RED.
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn a_switch_turned_off_between_stages_still_wakes_the_direct_mention() {
        use buzz_db::push::MatchStage;
        let scratch = crate::test_support::ScratchDatabase::migrated("push_stages").await;
        let on = scratch_state(&scratch, true).await;
        let off = with_switch(&on, false);
        let world = GroupWorld::new(&on).await;
        let direct_tag = || Tag::parse(["p", &world.direct.public_key().to_hex()]).unwrap();

        let event = world.send(vec![direct_tag()]).await;
        let batch = world.claim(&on, MatchStage::Ordinary).await.expect("job");
        assert!(
            super::process_match_batch(&on, batch).await,
            "a committed handoff is reported so the group loop is woken"
        );
        assert_eq!(world.woken(&event).await, who(&[&world.legacy]));

        // A read on the other pod would hang: it must not be tried.
        let _gate = hold_group_reads(world.community);
        let late = nostr::Keys::generate();
        world.lease(&late, true, false).await;
        let batch = world
            .claim(&off, MatchStage::Group)
            .await
            .expect("group job");
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            super::process_group_batch(&off, batch),
        )
        .await
        .expect("no group read with the switch off");
        assert_eq!(
            world.woken(&event).await,
            who(&[&world.legacy, &world.direct]),
            "the direct mention is woken; the group member and the later lease are not"
        );
        assert_eq!(world.row(&event).await, None, "done, not dropped unmatched");

        // The ordinary pass with the switch off defers nothing: the opted-in
        // leases match on literal `p`, as on a relay without groups.
        let second = world.send(vec![direct_tag()]).await;
        let batch = world.claim(&off, MatchStage::Ordinary).await.expect("job");
        super::process_match_batch(&off, batch).await;
        assert_eq!(
            world.woken(&second).await,
            who(&[&world.legacy, &late, &world.direct])
        );
        assert_eq!(world.row(&second).await, None, "nothing is handed off");
        release_group_reads(world.community);
    }
}
