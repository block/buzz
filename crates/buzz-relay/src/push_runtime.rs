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
/// its listed channels, where a mention reaches a non-member, and the lease
/// authors' followed and muted threads among the batch's replies.
struct MatchContext {
    leases: Vec<buzz_db::push::MatchLease>,
    memberships: std::collections::HashSet<(uuid::Uuid, Vec<u8>)>,
    named_only: NamedOnlyChannels,
    listed: std::collections::HashSet<uuid::Uuid>,
    threads: ThreadChoices,
}

/// By (channel, thread root), then lease author: `true` when they follow the
/// thread, `false` when they muted or unfollowed it. Threads in the default
/// state are absent.
type ThreadChoices = HashMap<(uuid::Uuid, Vec<u8>), HashMap<Vec<u8>, bool>>;

/// The thread a reply is in, by the rule ingest uses (`None` for a top-level
/// message).
fn thread_root(event: &nostr::Event) -> Option<Vec<u8>> {
    let (root, _) = buzz_core::nip10::parse_thread_markers(&event.tags).resolve()?;
    hex::decode(root).ok()
}

/// The batch's lease authors' stored choices for the threads its replies are
/// in, in one statement.
async fn load_thread_choices(
    state: &AppState,
    batch: &buzz_db::push::ClaimedMatchBatch,
    channels: &[uuid::Uuid],
    authors: &[Vec<u8>],
) -> anyhow::Result<ThreadChoices> {
    let mut roots: Vec<Vec<u8>> = batch
        .jobs
        .iter()
        .filter_map(|job| thread_root(&job.event.event))
        .collect();
    roots.sort_unstable();
    roots.dedup();
    let mut threads = ThreadChoices::new();
    for choice in state
        .db
        .push_thread_choices(
            Scope::Channels(batch.community, channels.to_vec()),
            authors,
            &roots,
        )
        .await?
    {
        threads
            .entry((choice.channel_id, choice.root_id))
            .or_default()
            .insert(choice.actor, choice.followed);
    }
    Ok(threads)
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
    let threads = load_thread_choices(state, batch, &channels, &authors).await?;
    Ok(MatchContext {
        leases,
        memberships,
        named_only,
        listed,
        threads,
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
    // A message that earns no attention (for agents only) wakes no one, under
    // any lease: a wake is a notification, and the client cannot hold back
    // one it was sent.
    if !buzz_core::attention::earns_attention(&job.event.event) {
        return Ok(wakes);
    }
    // Collected once per event: the per-lease check below runs for every
    // non-member lease on every listed-channel message.
    let mentioned = match job.event.channel_id {
        Some(channel) if context.listed.contains(&channel) => mentioned_readers(&job.event.event),
        _ => HashSet::new(),
    };
    let choices = job
        .event
        .channel_id
        .zip(thread_root(&job.event.event))
        .and_then(|thread| context.threads.get(&thread));
    for lease in &context.leases {
        let author_hex = hex::encode(&lease.author);
        if !reader_authorized_for_event(&job.event.event, &author_hex) {
            continue;
        }
        if let Some(channel) = job.event.channel_id {
            if !context
                .memberships
                .contains(&(channel, lease.author.clone()))
                && !mentioned.contains(author_hex.as_str())
            {
                continue;
            }
        }
        let followed = choices.and_then(|choices| choices.get(&lease.author).copied());
        // A thread the author muted or unfollowed wakes them only for a
        // mention, as the read API counts only mentions there. That an
        // unfollow is a mute is an open product question
        // (`docs/buzz-v1-activity.md`, Open questions).
        if followed == Some(false) && !mentions_reader(&job.event.event, &author_hex) {
            continue;
        }
        let subscriptions: Vec<Subscription> = serde_json::from_value(lease.subscriptions.clone())?;
        let reader = Reader {
            author_hex: &author_hex,
            followed,
        };
        let Some(class) = lease_class(&subscriptions, job, context, &reader)? else {
            continue;
        };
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

/// A lease's author, and their choice for the event's thread.
struct Reader<'a> {
    author_hex: &'a str,
    /// `Some(true)` when they follow the thread, `Some(false)` when they
    /// muted or unfollowed it, `None` for the default or no thread.
    followed: Option<bool>,
}

/// The highest class among the lease's subscriptions that match the event
/// and are not suppressed, or `None` when none is.
fn lease_class<'s>(
    subscriptions: &'s [Subscription],
    job: &buzz_db::push::BatchedMatch,
    context: &MatchContext,
    reader: &Reader<'_>,
) -> anyhow::Result<Option<&'s str>> {
    let mut class: Option<&str> = None;
    for sub in subscriptions {
        if !subscription_matches(sub, job, context, reader)? {
            continue;
        }
        if class.is_none_or(|old| class_rank(&sub.class) > class_rank(old)) {
            class = Some(&sub.class);
        }
    }
    Ok(class)
}

/// Whether one subscription asks for the event: its follow opt-in, its
/// filter's authorization and channel scope, the filter itself, and then
/// suppression.
fn subscription_matches(
    sub: &Subscription,
    job: &buzz_db::push::BatchedMatch,
    context: &MatchContext,
    reader: &Reader<'_>,
) -> anyhow::Result<bool> {
    // Followed-thread wakes are opt-in per subscription, an open product
    // question; without the flag a follow changes nothing. Your own reply
    // never wakes you through a follow.
    let follow_wakes =
        reader.followed == Some(true) && job.event.event.pubkey.to_hex() != reader.author_hex;
    if sub.followed_threads && !follow_wakes {
        return Ok(false);
    }
    let filter: Filter = serde_json::from_value(serde_json::Value::Object(sub.filter.clone()))?;
    let matched = push_filter_authorized_for_event(&filter, &job.event.event, reader.author_hex)
        && push_filter_reads_channel(&filter, job.event.channel_id, &context.named_only)
        && filters_match(std::slice::from_ref(&filter), &job.event);
    Ok(matched && !suppressed(sub, &job.event))
}

/// Whether a matched event is dropped by the subscription's `ignore`
/// filters or its hellthread gate.
fn suppressed(sub: &Subscription, event: &buzz_core::StoredEvent) -> bool {
    let ignored = sub.ignore.iter().any(|raw| {
        serde_json::from_value::<Filter>(serde_json::Value::Object(raw.clone()))
            .is_ok_and(|f| filters_match(&[f], event))
    });
    let p_count = event
        .event
        .tags
        .iter()
        .filter(|t| t.kind().to_string() == "p" && !is_workflow_owner_attribution(&event.event, t))
        .count() as u64;
    ignored
        || sub
            .suppress
            .as_ref()
            .is_some_and(|s| p_count > s.p_tags_max)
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
/// member, or the event mentions them and the channel is still listed.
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
    Ok(state
        .db
        .get_event_by_id(Scope::Channel(wake.community, channel), &wake.event_id)
        .await?
        .is_some_and(|stored| mentions_reader(&stored.event, &author_hex)))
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
            threads: Default::default(),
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
            threads: Default::default(),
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
                threads: Default::default(),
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

    /// A message for agents only wakes no one, even a member it tags and a
    /// lease that names its channel. Mutation: drop the attention check →
    /// RED (both leases wake for the quiet message).
    #[test]
    fn a_message_for_agents_only_wakes_no_one() {
        let person = nostr::Keys::generate();
        let agent = nostr::Keys::generate();
        let channel = uuid::Uuid::new_v4();
        let person_hex = person.public_key().to_hex();
        let lease = |filter: serde_json::Value| buzz_db::push::MatchLease {
            author: person.public_key().to_bytes().to_vec(),
            installation_id: "phone".into(),
            generation: 1,
            subscriptions: serde_json::json!([{"filter": filter, "class": "default"}]),
            expires_at: Utc::now().timestamp() + 3600,
        };
        let context = MatchContext {
            leases: vec![
                lease(serde_json::json!({"kinds": [9], "#p": [person_hex]})),
                lease(serde_json::json!({"kinds": [9], "#h": [channel.to_string()]})),
            ],
            memberships: [(channel, person.public_key().to_bytes().to_vec())]
                .into_iter()
                .collect(),
            named_only: NamedOnlyChannels::default(),
            listed: Default::default(),
            threads: Default::default(),
        };
        let wakes = |audience: Option<&str>| {
            let mut builder = EventBuilder::new(Kind::Custom(9), "status")
                .tag(Tag::public_key(person.public_key()))
                .tag(Tag::parse(["h", &channel.to_string()]).unwrap());
            if let Some(audience) = audience {
                builder = builder.tag(Tag::parse(["audience", audience]).unwrap());
            }
            let job = buzz_db::push::BatchedMatch {
                event: buzz_core::StoredEvent::new(
                    builder.sign_with_keys(&agent).unwrap(),
                    Some(channel),
                ),
                attempt: 1,
            };
            match_job(&job, &context).unwrap().len()
        };
        assert_eq!(wakes(None), 2, "for everyone");
        assert_eq!(wakes(Some("details")), 2, "details are for people");
        assert_eq!(wakes(Some("agents")), 0, "for agents only");
    }

    /// A context in which each lease's author is a member of `channel`.
    fn member_leases(
        channel: uuid::Uuid,
        leases: &[(&nostr::Keys, Value)],
        threads: ThreadChoices,
    ) -> MatchContext {
        let author = |keys: &nostr::Keys| keys.public_key().to_bytes().to_vec();
        MatchContext {
            leases: leases
                .iter()
                .map(|(keys, subscriptions)| buzz_db::push::MatchLease {
                    author: author(keys),
                    installation_id: "phone".into(),
                    generation: 1,
                    subscriptions: subscriptions.clone(),
                    expires_at: Utc::now().timestamp() + 3600,
                })
                .collect(),
            memberships: leases
                .iter()
                .map(|(keys, _)| (channel, author(keys)))
                .collect(),
            named_only: NamedOnlyChannels::default(),
            listed: Default::default(),
            threads,
        }
    }

    /// A message in `channel`, a reply in `thread` when given, tagging
    /// `mentioned`.
    fn message_job(
        sender: &nostr::Keys,
        channel: uuid::Uuid,
        thread: Option<&nostr::Event>,
        mentioned: &[&nostr::Keys],
    ) -> buzz_db::push::BatchedMatch {
        let mut builder = EventBuilder::new(Kind::Custom(9), "hi")
            .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
            .tags(
                mentioned
                    .iter()
                    .map(|keys| Tag::public_key(keys.public_key())),
            );
        if let Some(thread) = thread {
            builder = builder.tag(Tag::parse(["e", &thread.id.to_hex(), "", "reply"]).unwrap());
        }
        buzz_db::push::BatchedMatch {
            event: buzz_core::StoredEvent::new(
                builder.sign_with_keys(sender).unwrap(),
                Some(channel),
            ),
            attempt: 1,
        }
    }

    /// Thread follows and mutes: a `followed_threads` subscription wakes only
    /// for someone else's reply in a thread its author follows; a muted or unfollowed
    /// thread wakes its author only for a mention; a follow changes nothing
    /// for a subscription without the flag. Mutations: drop the
    /// `followed_threads` check → RED (the follower wakes for the top-level
    /// message and the other thread); drop the muted skip → RED (the muter
    /// wakes through `#h` for a reply that does not tag them); skip a muted
    /// thread even for a mention → RED; drop the own-reply check → RED (the
    /// follower wakes for their own reply).
    #[test]
    fn followed_threads_wake_and_muted_threads_wait_for_a_mention() {
        let [follower, muter, plain, sender] = std::array::from_fn(|_| nostr::Keys::generate());
        let channel = uuid::Uuid::new_v4();
        let author = |keys: &nostr::Keys| keys.public_key().to_bytes().to_vec();
        let topic = |text: &str| {
            EventBuilder::new(Kind::Custom(9), text)
                .sign_with_keys(&sender)
                .unwrap()
        };
        let (root, other_root) = (topic("a topic"), topic("another topic"));
        let choices = [
            (author(&follower), true),
            (author(&muter), false),
            (author(&plain), true),
        ];
        let threads = [(
            (channel, root.id.as_bytes().to_vec()),
            choices.into_iter().collect(),
        )];
        let context = member_leases(
            channel,
            &[
                (
                    &follower,
                    serde_json::json!([{"filter": {"kinds": [9]}, "class": "default",
                        "followed_threads": true}]),
                ),
                (
                    &muter,
                    serde_json::json!([
                        {"filter": {"kinds": [9], "#h": [channel.to_string()]}, "class": "default"},
                        {"filter": {"kinds": [9], "#p": [muter.public_key().to_hex()]},
                            "class": "default"},
                    ]),
                ),
                (
                    &plain,
                    serde_json::json!([{"filter": {"kinds": [9],
                        "#p": [plain.public_key().to_hex()]}, "class": "default"}]),
                ),
            ],
            threads.into_iter().collect(),
        );
        let woken = |from: &nostr::Keys, thread: Option<&nostr::Event>, mentioned: &[_]| {
            match_job(&message_job(from, channel, thread, mentioned), &context)
                .unwrap()
                .into_iter()
                .map(|wake| wake.author)
                .collect::<Vec<_>>()
        };
        let (f, m) = (author(&follower), author(&muter));
        let cases = [
            // A reply in the thread: only the follower.
            woken(&sender, Some(&root), &[]),
            // A mention in a muted thread still gets through.
            woken(&sender, Some(&root), &[&muter]),
            // A top-level message and a thread no one chose: the follower's
            // subscription matches neither.
            woken(&sender, None, &[]),
            woken(&sender, Some(&other_root), &[]),
            // The follower's own reply wakes no one: the muter waits for a
            // mention.
            woken(&follower, Some(&root), &[]),
        ];
        assert_eq!(
            cases,
            [
                vec![f.clone()],
                vec![f, m.clone()],
                vec![m.clone()],
                vec![m],
                vec![]
            ]
        );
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
            threads: Default::default(),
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

    /// A channel and thread root in one community, where members set their
    /// follows and leases.
    struct Room<'a> {
        state: &'a crate::state::AppState,
        community: buzz_core::CommunityId,
        channel: uuid::Uuid,
        root: &'a nostr::Event,
    }

    /// A member's follow of the room's thread, and their lease.
    struct Follower<'a> {
        /// Distinguishes the lease's source id and endpoint.
        n: u8,
        keys: &'a nostr::Keys,
        follow: buzz_db::personal_read::Follow,
        subscriptions: &'a serde_json::Value,
    }

    impl Room<'_> {
        /// Add the member, set their follow through the read API, and
        /// activate their lease.
        async fn add(&self, who: Follower<'_>) {
            use buzz_db::personal_read::{IntentOutcome, ReadIntent, ReadTarget};
            let db = &self.state.db;
            let pubkey = who.keys.public_key().to_bytes();
            let member = buzz_core::channel::MemberRole::Member;
            let in_channel = Scope::Channel(self.community, self.channel);
            db.add_member(in_channel, &pubkey, member, None)
                .await
                .expect("add member");
            let intent = ReadIntent::SetFollow {
                target: ReadTarget {
                    channel_id: self.channel,
                    root_id: Some(self.root.id.to_hex()),
                },
                follow: who.follow,
            };
            let user = Scope::User(self.community, who.keys.public_key());
            let applied = db.apply_personal_read_intent(user, &intent).await;
            assert_eq!(applied.expect("set follow"), IntentOutcome::Applied);
            let outcome = buzz_db::push::replace_active_lease(
                db.pool(),
                self.community,
                &pubkey,
                "phone",
                buzz_db::push::LeaseVersion {
                    source_event_id: &[who.n + 1; 32],
                    source_created_at: 10,
                    generation: 1,
                    expires_at: i64::MAX / 2,
                },
                buzz_db::push::ActiveLease {
                    endpoint_hash: &[who.n + 42; 32],
                    endpoint_grant: "opaque-grant",
                    max_class: "default",
                    subscriptions: who.subscriptions,
                },
            )
            .await;
            assert_eq!(
                outcome.expect("activate lease"),
                buzz_db::push::ReplaceLeaseOutcome::Accepted
            );
        }
    }

    /// Stored follows reach the matcher: a `set_follow` through the read API
    /// is loaded once per batch, so a reply wakes the member who follows its
    /// thread through a `followed_threads` lease, and not the member who
    /// unfollowed it through a lease naming the channel. Mutations: load no
    /// choices → RED (no one wakes); load only followed rows → RED (the
    /// unfollower wakes).
    #[tokio::test]
    #[ignore = "requires Postgres and Redis"]
    async fn stored_thread_follows_reach_the_matcher() {
        use crate::handlers::group_state_postgres_tests::{create_channel, http_auth};
        use crate::handlers::ingest::ingest_event;
        use buzz_db::personal_read::Follow;

        let state = crate::api::bridge::postgres_tests::bridge_handler_test_state()
            .await
            .expect("local Postgres and Redis");
        let host = format!("push-follow-{}.local", uuid::Uuid::new_v4().simple());
        let db = &state.db;
        let community = db
            .ensure_configured_community(Scope::Fleet, &host)
            .await
            .unwrap()
            .id;
        let tenant = buzz_core::TenantContext::resolved(community, &host);
        let [poster, follower, unfollower] = std::array::from_fn(|_| nostr::Keys::generate());
        let channel = create_channel(&state, &tenant, &poster, &[]).await;
        let h = Tag::parse(["h", &channel.to_string()]).unwrap();
        let root = EventBuilder::new(Kind::Custom(9), "a topic").tag(h.clone());
        let root = root.sign_with_keys(&poster).unwrap();
        let marker = Tag::parse(["e", &root.id.to_hex(), "", "reply"]).unwrap();
        let reply = EventBuilder::new(Kind::Custom(9), "more on it").tags([h, marker]);
        let reply = reply.sign_with_keys(&poster).unwrap();
        for event in [&root, &reply] {
            let ingested = ingest_event(&state, &tenant, event.clone(), http_auth(&poster)).await;
            assert!(ingested.expect("ingest message").accepted);
        }
        let followed = serde_json::json!([{"filter": {"kinds": [9]}, "class": "default",
            "followed_threads": true}]);
        let named = serde_json::json!([{"filter": {"kinds": [9], "#h": [channel]},
            "class": "default"}]);
        let room = Room {
            state: &state,
            community,
            channel,
            root: &root,
        };
        room.add(Follower {
            n: 0,
            keys: &follower,
            follow: Follow::Followed,
            subscriptions: &followed,
        })
        .await;
        room.add(Follower {
            n: 1,
            keys: &unfollower,
            follow: Follow::Unfollowed,
            subscriptions: &named,
        })
        .await;
        let stored = db
            .get_event_by_id(Scope::Community(community), reply.id.as_bytes())
            .await;
        let job = buzz_db::push::BatchedMatch {
            event: stored.expect("load reply").expect("stored reply"),
            attempt: 1,
        };
        let batch = buzz_db::push::ClaimedMatchBatch {
            community,
            claim_id: uuid::Uuid::new_v4(),
            jobs: vec![job],
        };
        let context = load_match_context(&state, &batch)
            .await
            .expect("match context");
        let woken = match_job(&batch.jobs[0], &context).expect("match");
        let woken: Vec<Vec<u8>> = woken.into_iter().map(|wake| wake.author).collect();
        assert_eq!(woken, [follower.public_key().to_bytes().to_vec()]);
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
}
