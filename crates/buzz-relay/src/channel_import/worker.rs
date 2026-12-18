//! Background worker that drains opt-in `channel_import_jobs` directly from S3
//! into PostgreSQL in bounded batches without hitting live WebSocket ingest.

use std::sync::Arc;
use std::time::Duration;

use buzz_core::tenant::TenantContext;
use buzz_core::CommunityId;
use buzz_db::channel::{ChannelType, ChannelVisibility};
use buzz_db::channel_import::{ChannelImportJob, ImportTargetMode, MAX_IMPORT_BATCH_SIZE};
use buzz_db::channel_members::MemberRole;
use buzz_db::{DbError, Scope};
use chrono::Utc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::channel_import::archive::S3ImportArchive;
use crate::channel_import::slack::{build_imported_events, TransformContext};
use crate::config::ChannelImportConfig;
use crate::handlers::discovery_repair::republish_missing_discovery;
use crate::state::AppState;

/// Poll interval when no channel import jobs are queued.
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Maximum sleep chunk during replica warm-up and lease-renewal cadence.
const LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(20);

enum JobError {
    /// Another worker reclaimed this job's lease; stop cleanly without failing the job.
    LeaseLost,
    /// Graceful worker shutdown; let the lease expire so another worker resumes idempotently.
    Shutdown,
    /// Genuine non-lease failure; mark the job failed under our lease token.
    Failed(String),
}

/// Spawn the background channel-import worker loop when S3 import is configured.
pub fn spawn(state: Arc<AppState>, shutdown: CancellationToken) -> Option<JoinHandle<()>> {
    let config = state.config.channel_import.clone()?;
    if let Err(error) = S3ImportArchive::for_community(&config, CommunityId::from_uuid(Uuid::nil()))
    {
        error!(%error, "channel import worker not started: invalid S3 configuration");
        return None;
    }

    info!(
        bucket = %config.s3_bucket,
        prefix = %config.s3_prefix,
        "Starting channel import worker"
    );

    Some(tokio::spawn(async move {
        run_loop(state, config, shutdown).await;
    }))
}

async fn run_loop(
    state: Arc<AppState>,
    import_cfg: ChannelImportConfig,
    shutdown: CancellationToken,
) {
    loop {
        if shutdown.is_cancelled() {
            return;
        }

        match state.db.claim_next_channel_import_job().await {
            Ok(Some(job)) => {
                let Some(lease_token) = job.lease_token else {
                    error!(
                        job_id = %job.id,
                        community_id = %job.community_id,
                        "claimed channel import job is missing lease_token; skipping"
                    );
                    continue;
                };

                match execute_job(&state, &import_cfg, &job, lease_token, &shutdown).await {
                    Ok(()) => {}
                    Err(JobError::LeaseLost) => {
                        warn!(
                            job_id = %job.id,
                            community_id = %job.community_id,
                            source_channel = %job.source_channel_name,
                            "channel import job lease lost; yielding to reclaiming worker"
                        );
                    }
                    Err(JobError::Shutdown) => {
                        info!(
                            job_id = %job.id,
                            community_id = %job.community_id,
                            source_channel = %job.source_channel_name,
                            "channel import worker shutting down mid-job; another worker will resume after lease expiry"
                        );
                        return;
                    }
                    Err(JobError::Failed(err)) => {
                        warn!(
                            job_id = %job.id,
                            community_id = %job.community_id,
                            source_channel = %job.source_channel_name,
                            error = %err,
                            "channel import job failed"
                        );
                        match state
                            .db
                            .fail_channel_import_job(
                                Scope::Community(job.community_id),
                                job.id,
                                lease_token,
                                &err,
                            )
                            .await
                        {
                            Ok(true) => {}
                            Ok(false) => {
                                warn!(
                                    job_id = %job.id,
                                    community_id = %job.community_id,
                                    "channel import lease already lost while marking job failed"
                                );
                            }
                            Err(mark_err) => {
                                error!(
                                    job_id = %job.id,
                                    error = %mark_err,
                                    "failed to mark channel import job as failed"
                                );
                            }
                        }
                    }
                }
            }
            Ok(None) => {
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(IDLE_POLL_INTERVAL) => {}
                }
            }
            Err(error) => {
                warn!(%error, "channel import worker failed to claim next job");
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(IDLE_POLL_INTERVAL) => {}
                }
            }
        }
    }
}

async fn renew_lease(
    state: &AppState,
    community: CommunityId,
    job_id: Uuid,
    lease_token: Uuid,
) -> Result<(), JobError> {
    match state
        .db
        .renew_channel_import_lease(Scope::Community(community), job_id, lease_token)
        .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(JobError::LeaseLost),
        Err(e) => Err(JobError::Failed(format!(
            "failed to renew channel import lease: {e}"
        ))),
    }
}

async fn execute_job(
    state: &Arc<AppState>,
    import_cfg: &ChannelImportConfig,
    job: &ChannelImportJob,
    lease_token: Uuid,
    shutdown: &CancellationToken,
) -> Result<(), JobError> {
    let community = job.community_id;
    let nip_fi_modes = crate::handlers::scheduled_send::deferred_disconnect_modes(state);
    if state
        .db
        .is_channel_import_nip_fi_fenced(Scope::Community(community), job, nip_fi_modes)
        .await
        .map_err(|e| JobError::Failed(format!("failed to check NIP-FI disconnect fence: {e}")))?
    {
        return Err(JobError::Failed(
            "requester disconnected under NIP-FI".to_string(),
        ));
    }

    let archive = S3ImportArchive::for_community(import_cfg, community)
        .map_err(|e| JobError::Failed(format!("invalid S3 archive configuration: {e}")))?;
    let mut last_lease_renew = tokio::time::Instant::now();

    // 1. Reserve/create or resolve the target channel.
    //    For `New` targets, reserve `target_channel_id` on the job row BEFORE
    //    calling idempotent `create_channel_with_id` so a crash at any point
    //    between reservation and channel creation reuses the exact same UUID
    //    rather than colliding on `idx_channels_listed_name`.
    let (target_channel_id, warm_until) = match (job.target_mode, job.target_channel_id) {
        (ImportTargetMode::Existing, Some(ch_id)) => (ch_id, job.warm_until),
        (ImportTargetMode::New, maybe_ch_id) => {
            let (ch_id, warm_until) = match maybe_ch_id {
                Some(existing_ch_id) => (existing_ch_id, job.warm_until),
                None => {
                    let reserved = state
                        .db
                        .reserve_channel_import_target_channel(
                            Scope::Community(community),
                            job.id,
                            lease_token,
                            Uuid::new_v4(),
                        )
                        .await
                        .map_err(|e| match e {
                            DbError::ChannelImportLeaseLost => JobError::LeaseLost,
                            other => JobError::Failed(format!(
                                "failed to reserve target channel on job: {other}"
                            )),
                        })?;
                    let reserved_id = reserved.target_channel_id.ok_or_else(|| {
                        JobError::Failed("reserved job is missing target_channel_id".to_string())
                    })?;
                    (reserved_id, reserved.warm_until)
                }
            };
            let desc = format!(
                "Imported Slack history from #{} ({})",
                job.source_channel_name, job.source_channel_id
            );
            state
                .db
                .create_channel_with_id(
                    Scope::Channel(community, ch_id),
                    &job.target_channel_name,
                    ChannelType::Stream,
                    ChannelVisibility::Open,
                    Some(&desc),
                    &job.requester_pubkey,
                    None,
                )
                .await
                .map_err(|e| JobError::Failed(format!("failed to create target channel: {e}")))?;
            state
                .db
                .add_member(
                    Scope::Channel(community, ch_id),
                    &job.requester_pubkey,
                    MemberRole::Owner,
                    None,
                )
                .await
                .map_err(|e| {
                    JobError::Failed(format!("failed to add requester as channel owner: {e}"))
                })?;
            (ch_id, warm_until)
        }
        (ImportTargetMode::Existing, None) => {
            return Err(JobError::Failed(
                "existing target mode job is missing target_channel_id".to_string(),
            ));
        }
    };

    // Ensure NIP-29 discovery events (kinds 39000–39002) exist for newly created
    // archive channels, including jobs resumed after a crash before discovery published.
    if job.target_mode == ImportTargetMode::New {
        let host = state
            .db
            .lookup_community_host(Scope::Fleet, community)
            .await
            .map_err(|e| JobError::Failed(format!("failed to look up community host: {e}")))?
            .ok_or_else(|| {
                JobError::Failed(format!("community {community} has no configured host"))
            })?;
        let tenant = TenantContext::resolved(community, host);
        republish_missing_discovery(&tenant, state, target_channel_id, "channel_import")
            .await
            .map_err(|e| {
                JobError::Failed(format!(
                    "failed to publish discovery events for channel {target_channel_id}: {e}"
                ))
            })?;
    }

    // 2. Load archive metadata & channel JSON from S3 while warm-up elapses.
    let index = archive
        .load_index()
        .await
        .map_err(|e| JobError::Failed(format!("failed to load archive index.json: {e}")))?;
    let entry = index
        .channels
        .iter()
        .find(|c| c.source_channel_id == job.source_channel_id)
        .ok_or_else(|| {
            JobError::Failed(format!(
                "source channel {} not found in archive index.json",
                job.source_channel_id
            ))
        })?;

    let users = archive
        .load_users()
        .await
        .map_err(|e| JobError::Failed(format!("failed to load archive users.json: {e}")))?;
    let messages = archive
        .load_channel_messages(&entry.s3_key)
        .await
        .map_err(|e| {
            JobError::Failed(format!(
                "failed to load channel archive {}: {e}",
                entry.s3_key
            ))
        })?;

    if last_lease_renew.elapsed() >= LEASE_RENEW_INTERVAL {
        renew_lease(state, community, job.id, lease_token).await?;
        last_lease_renew = tokio::time::Instant::now();
    }

    // 3. Build transform lookup tables, reusing a frozen attribution map on
    //    lease-recovery retries or resolving & freezing emails -> pubkeys before
    //    the first batch so deterministic event IDs never drift across resumes.
    let mut ctx = TransformContext::default();
    for ch in &index.channels {
        ctx.channel_names
            .insert(ch.source_channel_id.clone(), ch.name.clone());
    }
    for user in &users {
        ctx.user_names
            .insert(user.id.clone(), user.best_display_name());
    }

    if let Some(ref frozen_json) = job.attribution_map {
        ctx.user_pubkeys = serde_json::from_value(frozen_json.clone()).map_err(|e| {
            JobError::Failed(format!("failed to deserialize frozen attribution map: {e}"))
        })?;
    } else {
        for user in &users {
            if shutdown.is_cancelled() {
                return Err(JobError::Shutdown);
            }
            if last_lease_renew.elapsed() >= LEASE_RENEW_INTERVAL {
                renew_lease(state, community, job.id, lease_token).await?;
                last_lease_renew = tokio::time::Instant::now();
            }
            if !user.is_bot {
                if let Some(email) = user.best_email() {
                    if let Some((local_part, domain)) = email.split_once('@') {
                        if let Ok(Some(profile)) = state
                            .db
                            .get_user_by_nip05(Scope::Home(community), local_part, domain)
                            .await
                        {
                            ctx.user_pubkeys
                                .insert(user.id.clone(), hex::encode(&profile.pubkey));
                        }
                    }
                }
            }
        }
        let serialized = serde_json::to_value(&ctx.user_pubkeys)
            .map_err(|e| JobError::Failed(format!("failed to serialize attribution map: {e}")))?;
        let canonical = state
            .db
            .freeze_channel_import_attribution_map(
                Scope::Community(community),
                job.id,
                lease_token,
                &serialized,
            )
            .await
            .map_err(|e| match e {
                DbError::ChannelImportLeaseLost => JobError::LeaseLost,
                other => {
                    JobError::Failed(format!("failed to freeze attribution map on job: {other}"))
                }
            })?;
        ctx.user_pubkeys = serde_json::from_value(canonical).map_err(|e| {
            JobError::Failed(format!(
                "failed to deserialize canonical attribution map: {e}"
            ))
        })?;
    }

    let transformed = build_imported_events(
        &state.relay_keypair,
        target_channel_id,
        messages,
        &ctx,
        job.cutoff_before_ts,
    )
    .map_err(JobError::Failed)?;

    // 4. Wait until the replica warm-up barrier elapses before writing backdated rows,
    //    renewing our lease every <=20s so the job cannot be reclaimed mid-wait.
    if let Some(until) = warm_until {
        let deadline = until + chrono::Duration::seconds(1);
        let now = Utc::now();
        if deadline > now {
            let total_wait = (deadline - now)
                .to_std()
                .unwrap_or_else(|_| Duration::from_secs(0));
            info!(
                job_id = %job.id,
                wait_secs = total_wait.as_secs(),
                "waiting for replica warm-up before writing backdated import batches"
            );
            loop {
                let remaining = (deadline - Utc::now())
                    .to_std()
                    .unwrap_or_else(|_| Duration::from_secs(0));
                if remaining.is_zero() {
                    break;
                }
                let step = remaining.min(LEASE_RENEW_INTERVAL);
                tokio::select! {
                    () = shutdown.cancelled() => {
                        return Err(JobError::Shutdown);
                    }
                    () = tokio::time::sleep(step) => {}
                }
                renew_lease(state, community, job.id, lease_token).await?;
                last_lease_renew = tokio::time::Instant::now();
            }
        }
    }

    // 5. Persist in bounded transactions directly into Postgres (0 live WS fan-out).
    //    Count total processed items (including idempotently skipped duplicates on
    //    crash-resume) so resumed jobs report accurate cumulative progress.
    let mut processed_messages: i32 = 0;
    let mut newly_inserted_messages: i32 = 0;
    let imported_threads = i32::try_from(transformed.thread_count).unwrap_or(i32::MAX);

    for chunk in transformed.items.chunks(MAX_IMPORT_BATCH_SIZE) {
        if shutdown.is_cancelled() {
            return Err(JobError::Shutdown);
        }
        if last_lease_renew.elapsed() >= LEASE_RENEW_INTERVAL {
            renew_lease(state, community, job.id, lease_token).await?;
            last_lease_renew = tokio::time::Instant::now();
        }
        let inserted = state
            .db
            .insert_imported_events_batch(
                Scope::Community(community),
                job.id,
                lease_token,
                target_channel_id,
                nip_fi_modes,
                chunk,
            )
            .await
            .map_err(|e| match e {
                DbError::ChannelImportLeaseLost => JobError::LeaseLost,
                DbError::ChannelImportDisconnected => {
                    JobError::Failed("requester disconnected under NIP-FI".to_string())
                }
                other => JobError::Failed(format!("failed to persist import batch: {other}")),
            })?;
        newly_inserted_messages =
            newly_inserted_messages.saturating_add(i32::try_from(inserted).unwrap_or(i32::MAX));
        processed_messages =
            processed_messages.saturating_add(i32::try_from(chunk.len()).unwrap_or(i32::MAX));
        let updated = state
            .db
            .update_channel_import_progress(
                Scope::Community(community),
                job.id,
                lease_token,
                processed_messages,
                imported_threads,
            )
            .await
            .map_err(|e| JobError::Failed(format!("failed to update import progress: {e}")))?;
        if !updated {
            return Err(JobError::LeaseLost);
        }
    }

    let completed = state
        .db
        .complete_channel_import_job(
            Scope::Community(community),
            job.id,
            lease_token,
            processed_messages,
            imported_threads,
        )
        .await
        .map_err(|e| JobError::Failed(format!("failed to mark import job completed: {e}")))?;
    if !completed {
        return Err(JobError::LeaseLost);
    }

    info!(
        job_id = %job.id,
        community_id = %community,
        target_channel_id = %target_channel_id,
        imported_messages = processed_messages,
        newly_inserted_messages,
        imported_threads = transformed.thread_count,
        orphan_roots_created = transformed.orphan_roots_created,
        "channel import job completed"
    );
    Ok(())
}
