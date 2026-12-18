//! Durable NIP-PL event matcher and gateway delivery worker.

use buzz_db::{
    push::{WakeCheck, WakeRetry},
    Scope,
};
use std::{
    collections::HashSet,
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

mod suppression;
use suppression::{final_wake_check, match_batch, send_suppression_applies};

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
                process_match_batch(state, batch, until).await;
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
/// batch's named-only channels (system channels and any type added later), its
/// listed channels, where a mention reaches a non-member, the lease
/// authors' `/buzz/v1` mutes and awake threads (empty unless
/// `push_v1_mutes_enabled`; `None` until [`match_batch`] loads them for the
/// leases whose filters matched, and when that load fails), whether
/// agents-only messages are skipped (`push_skip_agents_only_enabled`), and
/// the skip-aware leases' installations by author, the only leases either
/// skip applies to.
#[cfg_attr(test, derive(Default))]
struct MatchContext {
    leases: Vec<buzz_db::push::MatchLease>,
    memberships: std::collections::HashSet<(uuid::Uuid, Vec<u8>)>,
    named_only: NamedOnlyChannels,
    listed: std::collections::HashSet<uuid::Uuid>,
    read_state: Option<buzz_db::push::PushReadState>,
    skip_agents_only: bool,
    skip_aware: SkipAwareLeases,
}

/// The skip-aware leases' installation ids, by lease author.
type SkipAwareLeases = std::collections::HashMap<Vec<u8>, std::collections::HashSet<String>>;

/// The installations of `leases` that are skip-aware (NIP-PL `skip_aware`).
fn skip_aware_leases(leases: &[buzz_db::push::MatchLease]) -> SkipAwareLeases {
    let mut aware = SkipAwareLeases::new();
    for lease in leases.iter().filter(|lease| lease.skip_aware) {
        aware
            .entry(lease.author.clone())
            .or_default()
            .insert(lease.installation_id.clone());
    }
    aware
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
    let either_skip_on =
        state.config.push_v1_mutes_enabled || state.config.push_skip_agents_only_enabled;
    Ok(MatchContext {
        skip_aware: if either_skip_on {
            skip_aware_leases(&leases)
        } else {
            SkipAwareLeases::new()
        },
        leases,
        memberships,
        named_only,
        listed,
        read_state: (!state.config.push_v1_mutes_enabled).then(Default::default),
        skip_agents_only: state.config.push_skip_agents_only_enabled,
    })
}

async fn enqueue_matches(
    state: &AppState,
    community: buzz_core::CommunityId,
    wakes: &[buzz_db::push::WakeRequest],
    claim: uuid::Uuid,
    other: &[&buzz_db::push::WakeRequest],
) -> bool {
    if wakes.is_empty() {
        return true;
    }
    match state
        .db
        .enqueue_push_wakes(Scope::Community(community), wakes, claim, other)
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

async fn process_match_batch(
    state: &AppState,
    batch: buzz_db::push::ClaimedMatchBatch,
    claim_until: chrono::DateTime<Utc>,
) {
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
    let mut settled = Settled::default();
    // Jobs whose wakes are pending the set-wise enqueue below: their
    // completion is decided by the flush, not by match evaluation.
    let mut pending = Vec::new();
    let mut wakes: Vec<buzz_db::push::WakeRequest> = Vec::new();
    let mut optional = suppression::PendingMutes::new();
    let results = match_batch(&batch, &context, &mut optional);
    let mut unresolved: HashSet<_> = optional
        .keys()
        .map(|probe| probe.event_id.clone())
        .collect();
    for (job, matched) in batch.jobs.iter().zip(results) {
        let match_queue_seconds = Utc::now()
            .signed_duration_since(job.event.received_at)
            .num_milliseconds()
            .max(0) as f64
            / 1_000.0;
        metrics::histogram!("buzz_push_match_queue_seconds").record(match_queue_seconds);
        let event_id = job.event.event.id.as_bytes().to_vec();
        let matched = matched.inspect_err(|e| {
            warn!(event_id=%job.event.event.id, attempt=job.attempt, "push match failed: {e}");
        });
        let result = match matched {
            Err(_) => {
                settled.settle(event_id, job.attempt, true);
                "error"
            }
            Ok(found) if found.is_empty() && !unresolved.contains(&event_id) => {
                settled.completed.push(event_id);
                "unmatched"
            }
            Ok(found) => {
                pending.push((event_id, job.attempt));
                wakes.extend(found);
                "matched"
            }
        };
        metrics::counter!("buzz_push_match_jobs_total", "result" => result).increment(1);
    }
    // Commit ready installations before any optional I/O. Only a failed
    // mandatory write can return a matched event to the queue.
    let remaining: Vec<_> = optional.values().flatten().collect();
    let ready_ok = enqueue_matches(state, community, &wakes, batch.claim_id, &remaining).await;
    let mut failed = HashSet::new();
    if !ready_ok {
        failed.extend(wakes.iter().map(|wake| wake.event_id.clone()));
    }
    if !optional.is_empty() {
        #[cfg(test)]
        v1_mutes_postgres_tests::before_match_lookup().await;
        let resolved = suppression::resolve_mutes(state, community, optional, claim_until).await;
        let remaining = if ready_ok {
            Vec::new()
        } else {
            wakes.iter().collect()
        };
        // A successful final enqueue retires the job in its transaction.
        // Only fully muted groups need separate completion below.
        for wake in &resolved {
            unresolved.remove(&wake.event_id);
        }
        if !enqueue_matches(state, community, &resolved, batch.claim_id, &remaining).await {
            failed.extend(resolved.into_iter().map(|wake| wake.event_id));
        }
    }
    for (event_id, attempt) in pending {
        let retry = failed.contains(&event_id);
        if retry || unresolved.contains(&event_id) {
            settled.settle(event_id, attempt, retry);
        }
    }
    if let Err(e) = state
        .db
        .complete_push_match_batch(
            Scope::Community(community),
            batch.claim_id,
            &settled.completed,
        )
        .await
    {
        warn!(%community, "push match batch completion failed: {e}");
    }
    if let Err(e) = state
        .db
        .retry_push_match_batch(
            Scope::Community(community),
            batch.claim_id,
            &settled.retry,
            Utc::now() + TimeDelta::seconds(2),
        )
        .await
    {
        warn!(%community, "push match batch retry failed: {e}");
    }
}

/// The batch's jobs by where they go once settled: done, or back for
/// another try.
#[derive(Debug, Default)]
struct Settled {
    completed: Vec<Vec<u8>>,
    retry: Vec<Vec<u8>>,
}

impl Settled {
    /// Where a job goes once its wakes, if any, are queued: back for another
    /// try when `again` (its match failed or its enqueue
    /// failed) and attempts remain, otherwise done. A poison event or lease
    /// must not retry forever or pin delivered outbox retention through the
    /// rematch guard. A partial enqueue restricts subsequent claims
    /// to the unfinished installations and their original generations.
    fn settle(&mut self, event_id: Vec<u8>, attempt: i32, again: bool) {
        if again && attempt < buzz_db::push::MAX_MATCH_ATTEMPTS {
            self.retry.push(event_id);
        } else {
            self.completed.push(event_id);
        }
    }
}

/// The wake each lease whose filters match this job would get, before its
/// author's own state is consulted. Pure: no DB access.
fn match_job(
    job: &buzz_db::push::BatchedMatch,
    context: &MatchContext,
) -> anyhow::Result<Vec<buzz_db::push::WakeRequest>> {
    let mut wakes = Vec::new();
    // Collected once per event: the per-lease check below runs for every
    // non-member lease on every listed-channel message.
    let mentioned = match job.event.channel_id {
        Some(channel) if context.listed.contains(&channel) => mentioned_readers(&job.event.event),
        _ => HashSet::new(),
    };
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
        let Some(subscriptions) = readable_subscriptions(lease) else {
            continue;
        };
        let mut class: Option<&str> = None;
        for (sub, filter) in &subscriptions {
            if !push_filter_authorized_for_event(filter, &job.event.event, &author_hex)
                || !push_filter_reads_channel(filter, job.event.channel_id, &context.named_only)
                || !filters_match(std::slice::from_ref(filter), &job.event)
            {
                continue;
            }
            let ignored = sub.ignore.iter().any(|raw| {
                serde_json::from_value::<Filter>(serde_json::Value::Object(raw.clone()))
                    .is_ok_and(|f| filters_match(&[f], &job.event))
            });
            let p_count = job
                .event
                .event
                .tags
                .iter()
                .filter(|t| {
                    t.kind().to_string() == "p"
                        && !is_workflow_owner_attribution(&job.event.event, t)
                })
                .count() as u64;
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

/// A lease's subscriptions with their parsed filters, or `None` when this
/// relay cannot read them (for example a field only a newer relay knows,
/// during a rolling deploy or after a rollback). Skipping the lease costs only
/// its own author's wake; failing the job would cost every reader of the
/// message theirs.
fn readable_subscriptions(
    lease: &buzz_db::push::MatchLease,
) -> Option<Vec<(Subscription, Filter)>> {
    let parsed = serde_json::from_value::<Vec<Subscription>>(lease.subscriptions.clone()).and_then(
        |subscriptions| {
            subscriptions
                .into_iter()
                .map(|sub| {
                    let filter =
                        serde_json::from_value(serde_json::Value::Object(sub.filter.clone()))?;
                    Ok((sub, filter))
                })
                .collect()
        },
    );
    match parsed {
        Ok(subscriptions) => Some(subscriptions),
        Err(error) => {
            // Per lease per message, so debug: the counter is the signal.
            debug!(installation = %lease.installation_id, %error, "push lease unreadable; skipped");
            metrics::counter!("buzz_push_lease_unreadable_total").increment(1);
            None
        }
    }
}

fn tags_mention_reader(tags: &nostr::Tags, reader: &str) -> bool {
    tags.iter().any(|tag| {
        tag.as_slice().first().is_some_and(|name| name == "p")
            && tag.content() == Some(reader)
            && !buzz_core::filter::workflow_owner_tag(tags, tag)
    })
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

fn push_admission(state: &AppState) -> buzz_db::operator_listener::DeliveryAdmission {
    buzz_db::operator_listener::DeliveryAdmission {
        require_membership: state.config.require_relay_membership,
        allow_owner_membership: state.config.allow_nip_oa_auth,
        require_allowlist: state.config.pubkey_allowlist_enabled,
    }
}

/// Send-time authorization for every wake class: the lease author still
/// passes the connection gate, and a channel wake still passes the channel
/// rule. Suppression runs separately after authorization.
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
    let Some(channel) = wake.channel_id else {
        return Ok(true);
    };
    channel_wake_authorized(state, wake, channel).await
}

/// Membership permits a channel wake. A nonmember needs a direct
/// mention in a channel that is still listed.
async fn channel_wake_authorized(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
    channel: uuid::Uuid,
) -> buzz_db::Result<bool> {
    let member = state
        .db
        .is_member(Scope::Channel(wake.community, channel), &wake.author)
        .await?;
    if member {
        return Ok(true);
    }
    if !channel_is_listed(state, wake.community, channel).await? {
        return Ok(false);
    }
    let reader = hex::encode(&wake.author);
    if let Some((_, tags)) = &wake.source {
        return Ok(tags_mention_reader(tags, &reader));
    }
    let stored = state
        .db
        .get_event_by_id(Scope::Channel(wake.community, channel), &wake.event_id)
        .await?;
    Ok(stored.is_some_and(|stored| mentions_reader(&stored.event, &reader)))
}

/// Whether `channel` is still listed, so a mention there reaches a nonmember.
async fn channel_is_listed(
    state: &AppState,
    community: buzz_core::CommunityId,
    channel: uuid::Uuid,
) -> buzz_db::Result<bool> {
    Ok(!state
        .db
        .listed_channels_among(Scope::Channels(community, [channel].to_vec()))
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
                        let mut budget = Duration::from_millis(250);
                        for wake in wakes {
                            found = true;
                            deliver_one(state, &http, wake, &mut budget).await;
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
    budget: &mut Duration,
) {
    let Some(outcome) = prepare_delivery(state, &claimed, budget).await else {
        return;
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
    #[cfg(test)]
    v1_mutes_postgres_tests::before_dispatch().await;
    // protect() verifies the serving lease immediately before and after I/O.
    let (serving_write, replay) = match buzz_deletion::acquire_push_delivery(
        &state.db,
        &outcome,
        push_admission(state),
    )
    .await
    {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            // Leave expired claims for recovery. Retire revoked grants and access.
            if authorize_or_settle(state, &outcome).await {
                let _ = revalidated(state, &outcome, WakeCheck::Plain).await;
            }
            return;
        }
        Err(error) if buzz_deletion::ServingWriteGuard::acquisition_is_fenced(&error) => {
            suppress(state, &outcome).await;
            return;
        }
        Err(error) => {
            warn!(wake=%outcome.id, %error, "could not admit push dispatch");
            defer_wake(state, &outcome).await;
            return;
        }
    };
    if !replay {
        let wake_queue_seconds = Utc::now()
            .signed_duration_since(outcome.queued_at)
            .num_milliseconds()
            .max(0) as f64
            / 1_000.0;
        metrics::histogram!("buzz_push_wake_queue_seconds").record(wake_queue_seconds);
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
        // A worker can crash after the gateway accepts a wake. As with a
        // timeout, a terminal attempt burns the stable request id. Its replay
        // is indistinguishable from another invalid-grant 404, but sending a
        // fresh id would double-deliver and defeat the gateway replay fence.
        // A gateway that is still sending the timed-out attempt answers 503
        // retry instead, so a 404 here means that attempt already finished.
        Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND && replay => {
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

async fn prepare_delivery(
    state: &AppState,
    claimed: &buzz_db::push::ClaimedWake,
    budget: &mut Duration,
) -> Option<Box<buzz_db::push::ClaimedWake>> {
    let check = if claimed.channel_id.is_some() && send_suppression_applies(state, claimed) {
        WakeCheck::Inspect
    } else {
        WakeCheck::Plain
    };
    let outcome = revalidated(state, claimed, check).await?;
    let Some(check) = final_wake_check(state, &outcome, tokio::time::Instant::now() + *budget)
    else {
        suppress(state, &outcome).await;
        return None;
    };
    finish_delivery_checks(state, &outcome, check, budget).await
}

async fn finish_delivery_checks(
    state: &AppState,
    outcome: &buzz_db::push::ClaimedWake,
    check: WakeCheck,
    budget: &mut Duration,
) -> Option<Box<buzz_db::push::ClaimedWake>> {
    if let WakeCheck::Mutes(deadline) = check {
        let started = tokio::time::Instant::now();
        let lookup = state.db.revalidate_push_wake(
            Scope::Community(outcome.community),
            outcome.id,
            outcome.claim_id,
            check,
        );
        let read = if started >= deadline {
            None
        } else {
            tokio::time::timeout_at(deadline, lookup).await.ok()
        };
        *budget = budget.saturating_sub(started.elapsed());
        match read {
            Some(Ok(buzz_db::push::RevalidateWakeOutcome::Suppressed)) => {
                suppress(state, outcome).await;
                return None;
            }
            Some(Ok(buzz_db::push::RevalidateWakeOutcome::ClaimExpired)) => {
                record_delivery("claim_expired");
                return None;
            }
            Some(Ok(buzz_db::push::RevalidateWakeOutcome::Deliver(_))) => {}
            Some(Err(_)) | None => {
                metrics::counter!("buzz_push_read_state_errors_total").increment(1);
            }
        }
        #[cfg(test)]
        v1_mutes_postgres_tests::after_lookup().await;
    }
    // Both a successful read and its fallback can outlive membership.
    if !authorize_or_settle(state, outcome).await {
        return None;
    }
    revalidated(state, outcome, WakeCheck::Plain).await
}

async fn authorize_or_settle(state: &AppState, outcome: &buzz_db::push::ClaimedWake) -> bool {
    match wake_authorized(state, outcome).await {
        Ok(true) => {}
        Ok(false) => {
            suppress(state, outcome).await;
            return false;
        }
        Err(e) => {
            warn!(wake=%outcome.id, "push membership revalidation failed: {e}");
            defer_wake(state, outcome).await;
            return false;
        }
    }
    true
}

async fn defer_wake(state: &AppState, outcome: &buzz_db::push::ClaimedWake) {
    let _ = state
        .db
        .retry_push_wake(
            Scope::Community(outcome.community),
            outcome.id,
            outcome.claim_id,
            Utc::now() + TimeDelta::seconds(2),
            WakeRetry::Deferred,
        )
        .await;
    record_delivery("retry");
}

async fn suppress(state: &AppState, wake: &buzz_db::push::ClaimedWake) {
    if let Err(error) = state
        .db
        .fail_push_wake(Scope::Community(wake.community), wake.id, wake.claim_id)
        .await
    {
        warn!(wake=%wake.id, %error, "failed to retire suppressed wake");
    }
    record_delivery("suppressed");
}

/// The claimed wake as it stands now, when it may still be sent. A wake that
/// can never be sent is failed; one whose claim alone ran out (the worker
/// took too long) is left for the next claim, since failing it would drop a
/// wake still owed; on an error it stays claimed until its claim runs out.
async fn revalidated(
    state: &AppState,
    wake: &buzz_db::push::ClaimedWake,
    check: WakeCheck,
) -> Option<Box<buzz_db::push::ClaimedWake>> {
    let checked = state
        .db
        .revalidate_push_wake(
            Scope::Community(wake.community),
            wake.id,
            wake.claim_id,
            check,
        )
        .await;
    match checked {
        Ok(buzz_db::push::RevalidateWakeOutcome::Deliver(wake)) => Some(wake),
        Ok(buzz_db::push::RevalidateWakeOutcome::ClaimExpired) => {
            record_delivery("claim_expired");
            None
        }
        Ok(buzz_db::push::RevalidateWakeOutcome::Suppressed) => {
            suppress(state, wake).await;
            None
        }
        Err(e) => {
            warn!(wake=%wake.id, "push revalidation failed: {e}");
            record_delivery("worker_error");
            None
        }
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
                WakeRetry::Transport,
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
                skip_aware: false,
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
            read_state: Some(Default::default()),
            skip_agents_only: false,
            skip_aware: Default::default(),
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
                skip_aware: false,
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
            read_state: Some(Default::default()),
            skip_agents_only: false,
            skip_aware: Default::default(),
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
                    skip_aware: false,
                    ..lease(&agent)
                }],
                memberships: [(channel, author(&agent))].into_iter().collect(),
                named_only: NamedOnlyChannels::default(),
                listed: Default::default(),
                read_state: Some(Default::default()),
                skip_agents_only: false,
                skip_aware: Default::default(),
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

    /// A lease this relay cannot read (here a subscription field it does not
    /// know, and a filter it cannot parse) is skipped on its own: the job
    /// still succeeds and every readable lease still wakes. Mutation: fail
    /// the job on an unreadable lease (the old `?`) → RED.
    #[test]
    fn an_unreadable_lease_costs_only_its_own_wake() {
        let channel = uuid::Uuid::new_v4();
        let readers: Vec<nostr::Keys> = (0..3).map(|_| nostr::Keys::generate()).collect();
        let subscriptions = [
            serde_json::json!([{"filter": {"kinds": [9]}, "class": "default"}]),
            serde_json::json!([{"filter": {"kinds": [9]}, "class": "default", "newer": true}]),
            serde_json::json!([{"filter": {"kinds": "nine"}, "class": "default"}]),
        ];
        let author = |keys: &nostr::Keys| keys.public_key().to_bytes().to_vec();
        let context = MatchContext {
            leases: readers
                .iter()
                .zip(subscriptions)
                .map(|(keys, subscriptions)| buzz_db::push::MatchLease {
                    author: author(keys),
                    installation_id: "phone".into(),
                    generation: 1,
                    subscriptions,
                    skip_aware: false,
                    expires_at: Utc::now().timestamp() + 3600,
                })
                .collect(),
            memberships: readers.iter().map(|keys| (channel, author(keys))).collect(),
            named_only: NamedOnlyChannels::default(),
            listed: Default::default(),
            read_state: Some(Default::default()),
            skip_agents_only: false,
            skip_aware: Default::default(),
        };
        let event = EventBuilder::new(Kind::Custom(9), "hi")
            .tag(Tag::parse(["h", &channel.to_string()]).unwrap())
            .sign_with_keys(&nostr::Keys::generate())
            .unwrap();
        let job = buzz_db::push::BatchedMatch {
            event: buzz_core::StoredEvent::new(event, Some(channel)),
            attempt: 1,
        };
        let woken: Vec<Vec<u8>> = match_job(&job, &context)
            .expect("an unreadable lease does not fail the job")
            .into_iter()
            .map(|wake| wake.author)
            .collect();
        assert_eq!(woken, vec![author(&readers[0])]);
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
                skip_aware: false,
                expires_at: Utc::now().timestamp() + 3600,
            }],
            named_only: NamedOnlyChannels::from_typed([(system, "system".to_owned())]),
            listed: [open].into_iter().collect(),
            read_state: Some(Default::default()),
            ..Default::default()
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
#[path = "push_runtime/v1_mutes_postgres_tests.rs"]
mod v1_mutes_postgres_tests;

#[cfg(test)]
#[path = "push_runtime/suppression_tests.rs"]
mod suppression_tests;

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
    use super::{channel_wake_authorized, load_match_context, match_job};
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
                        skip_aware: false,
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
            retry_targets: Default::default(),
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
                        skip_aware: false,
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
            retry_targets: Default::default(),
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
                    skip_aware: false,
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
            retry_targets: Default::default(),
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
            source: None,
            channel_id: job.event.channel_id,
            author: outsider_bytes.clone(),
            installation_id: "phone".into(),
            lease_generation: 1,
            endpoint_grant: "opaque-grant".into(),
            class: "default".into(),
            skip_aware: false,
            expires_at: i64::MAX / 2,
            queued_at: chrono::Utc::now(),
            attempt: 1,
        };
        let authorizes = |index: usize, channel: uuid::Uuid| {
            let wake = wake(&batch.jobs[index]);
            let state = &state;
            async move {
                channel_wake_authorized(state, &wake, channel)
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
