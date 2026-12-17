//! Background worker that drains opt-in `channel_import_jobs` directly from S3
//! into PostgreSQL in bounded batches without hitting live WebSocket ingest.

use std::sync::Arc;
use std::time::Duration;

use buzz_db::channel::{ChannelType, ChannelVisibility};
use buzz_db::channel_import::{ChannelImportJob, ImportTargetMode, MAX_IMPORT_BATCH_SIZE};
use buzz_db::channel_members::MemberRole;
use buzz_db::Scope;
use chrono::Utc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::channel_import::archive::S3ImportArchive;
use crate::channel_import::slack::{build_imported_events, TransformContext};
use crate::state::AppState;

/// Poll interval when no channel import jobs are queued.
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Spawn the background channel-import worker loop when S3 import is configured.
pub fn spawn(state: Arc<AppState>, shutdown: CancellationToken) -> Option<JoinHandle<()>> {
    let config = state.config.channel_import.as_ref()?;
    let archive = match S3ImportArchive::from_config(config) {
        Ok(archive) => archive,
        Err(error) => {
            error!(%error, "channel import worker not started: invalid S3 configuration");
            return None;
        }
    };

    info!(
        bucket = %config.s3_bucket,
        prefix = %config.s3_prefix,
        "Starting channel import worker"
    );

    Some(tokio::spawn(async move {
        run_loop(state, archive, shutdown).await;
    }))
}

async fn run_loop(state: Arc<AppState>, archive: S3ImportArchive, shutdown: CancellationToken) {
    loop {
        if shutdown.is_cancelled() {
            return;
        }

        match state.db.claim_next_channel_import_job().await {
            Ok(Some(job)) => {
                if let Err(err) = execute_job(&state, &archive, &job, &shutdown).await {
                    warn!(
                        job_id = %job.id,
                        community_id = %job.community_id,
                        source_channel = %job.source_channel_name,
                        error = %err,
                        "channel import job failed"
                    );
                    if let Err(mark_err) = state
                        .db
                        .fail_channel_import_job(Scope::Community(job.community_id), job.id, &err)
                        .await
                    {
                        error!(
                            job_id = %job.id,
                            error = %mark_err,
                            "failed to mark channel import job as failed"
                        );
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

async fn execute_job(
    state: &AppState,
    archive: &S3ImportArchive,
    job: &ChannelImportJob,
    shutdown: &CancellationToken,
) -> Result<(), String> {
    let community = job.community_id;

    // 1. Resolve or create the target channel.
    let (target_channel_id, warm_until) = match (job.target_mode, job.target_channel_id) {
        (ImportTargetMode::Existing, Some(ch_id)) => (ch_id, job.warm_until),
        (ImportTargetMode::New, Some(ch_id)) => (ch_id, job.warm_until),
        (ImportTargetMode::New, None) => {
            let desc = format!(
                "Imported Slack history from #{} ({})",
                job.source_channel_name, job.source_channel_id
            );
            let channel = state
                .db
                .create_channel(
                    Scope::Home(community),
                    &job.target_channel_name,
                    ChannelType::Stream,
                    ChannelVisibility::Open,
                    Some(&desc),
                    &job.requester_pubkey,
                    None,
                )
                .await
                .map_err(|e| format!("failed to create target channel: {e}"))?;
            state
                .db
                .add_member(
                    Scope::Channel(community, channel.id),
                    &job.requester_pubkey,
                    MemberRole::Owner,
                    None,
                )
                .await
                .map_err(|e| format!("failed to add requester as channel owner: {e}"))?;
            state
                .db
                .set_channel_import_target_channel(Scope::Community(community), job.id, channel.id)
                .await
                .map_err(|e| format!("failed to record target channel on job: {e}"))?;
            let refreshed = state
                .db
                .get_channel_import_job(Scope::Community(community), job.id)
                .await
                .map_err(|e| format!("failed to reload job after channel creation: {e}"))?
                .and_then(|j| j.warm_until);
            (channel.id, refreshed)
        }
        (ImportTargetMode::Existing, None) => {
            return Err("existing target mode job is missing target_channel_id".to_string());
        }
    };

    // 2. Load archive metadata & channel JSON from S3 while warm-up elapses.
    let index = archive
        .load_index()
        .await
        .map_err(|e| format!("failed to load archive index.json: {e}"))?;
    let entry = index
        .channels
        .iter()
        .find(|c| c.source_channel_id == job.source_channel_id)
        .ok_or_else(|| {
            format!(
                "source channel {} not found in archive index.json",
                job.source_channel_id
            )
        })?;

    let users = archive
        .load_users()
        .await
        .map_err(|e| format!("failed to load archive users.json: {e}"))?;
    let messages = archive
        .load_channel_messages(&entry.s3_key)
        .await
        .map_err(|e| format!("failed to load channel archive {}: {e}", entry.s3_key))?;

    // 3. Build transform lookup tables, resolving emails to verified community pubkeys.
    let mut ctx = TransformContext::default();
    for ch in &index.channels {
        ctx.channel_names
            .insert(ch.source_channel_id.clone(), ch.name.clone());
    }
    for user in &users {
        ctx.user_names
            .insert(user.id.clone(), user.best_display_name());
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

    let transformed = build_imported_events(
        &state.relay_keypair,
        target_channel_id,
        messages,
        &ctx,
        job.cutoff_before_ts,
    )?;

    // 4. Wait until the replica warm-up barrier elapses before writing backdated rows.
    if let Some(until) = warm_until {
        let now = Utc::now();
        if until > now {
            let wait = (until - now)
                .to_std()
                .unwrap_or_else(|_| Duration::from_secs(0))
                + Duration::from_secs(1);
            info!(
                job_id = %job.id,
                wait_secs = wait.as_secs(),
                "waiting for replica warm-up before writing backdated import batches"
            );
            tokio::select! {
                () = shutdown.cancelled() => {
                    return Err("worker shut down during warm-up".to_string());
                }
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    // 5. Persist in bounded transactions directly into Postgres (0 live WS fan-out).
    let mut imported_messages: i32 = 0;
    for chunk in transformed.items.chunks(MAX_IMPORT_BATCH_SIZE) {
        if shutdown.is_cancelled() {
            return Err("worker shut down mid-import; retry is idempotent".to_string());
        }
        let inserted = state
            .db
            .insert_imported_events_batch(
                Scope::Community(community),
                job.id,
                target_channel_id,
                chunk,
            )
            .await
            .map_err(|e| format!("failed to persist import batch: {e}"))?;
        imported_messages = imported_messages.saturating_add(inserted as i32);
        let _ = state
            .db
            .update_channel_import_progress(
                Scope::Community(community),
                job.id,
                imported_messages,
                transformed.thread_count as i32,
            )
            .await;
    }

    state
        .db
        .complete_channel_import_job(
            Scope::Community(community),
            job.id,
            imported_messages,
            transformed.thread_count as i32,
        )
        .await
        .map_err(|e| format!("failed to mark import job completed: {e}"))?;

    info!(
        job_id = %job.id,
        community_id = %community,
        target_channel_id = %target_channel_id,
        imported_messages,
        imported_threads = transformed.thread_count,
        orphan_roots_created = transformed.orphan_roots_created,
        "channel import job completed"
    );
    Ok(())
}
