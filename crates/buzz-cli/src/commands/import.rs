//! `buzz import` — stream standard external chat exports (e.g. Slack `.zip`) into
//! Buzz channels using the relay's `/buzz/v1/imports` bulk session API.

use std::path::PathBuf;
use std::time::Duration;

use buzz_import::slack::{convert_slack_messages, MissingMediaPolicy, SlackConvertOptions};
use buzz_import::slack_zip::SlackExportZip;
use buzz_import::{
    compute_batch_digest, validate_batch_request, validate_start_request, CommitImportBatchRequest,
    CommitImportBatchResponse, ImportMessage, ImportSessionResponse, StartImportSessionRequest,
    MAX_BATCH_BYTES, MAX_BATCH_MESSAGES,
};
use clap::{Subcommand, ValueEnum};
use reqwest::StatusCode;
use serde_json::json;
use uuid::Uuid;

use crate::client::BuzzClient;
use crate::error::CliError;

/// Maximum serialized JSON byte budget per batch (leaving headroom below the
/// relay's 2 MiB ceiling for framing/metadata).
const CLIENT_BATCH_BYTE_BUDGET: usize = MAX_BATCH_BYTES - 32 * 1024;
/// Maximum retry attempts per batch on transient 5xx/network errors.
const MAX_BATCH_RETRIES: u32 = 4;
/// Maximum total warm-up / session-resume wait cycles per batch so repeated
/// `425 Too Early` or `410 Gone` responses cannot loop forever.
const MAX_BATCH_WAIT_ATTEMPTS: u32 = 24;
/// Hard ceiling on any single server-requested sleep duration.
const MAX_SLEEP_SECS: u64 = 120;
/// NIP-11 `supported_extensions` token required before creating a channel or
/// starting an import session.
const REQUIRED_IMPORT_EXTENSION: &str = "buzz-v1-channel-import";

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum MissingMediaArg {
    /// Emit neutral metadata-only attachment stubs when files were not uploaded.
    Placeholder,
    /// Omit attachments that have no uploaded Blossom URL.
    Omit,
    /// Abort if any attachment has no uploaded Blossom URL.
    Fail,
}

impl From<MissingMediaArg> for MissingMediaPolicy {
    fn from(arg: MissingMediaArg) -> Self {
        match arg {
            MissingMediaArg::Placeholder => Self::Placeholder,
            MissingMediaArg::Omit => Self::Omit,
            MissingMediaArg::Fail => Self::Fail,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ImportVisibilityArg {
    /// Open community stream channel.
    Open,
    /// Private invite-only stream channel.
    Private,
}

#[derive(Subcommand)]
pub enum ImportCmd {
    /// Import one channel from a standard Slack workspace export `.zip`
    Slack {
        /// Path to the local Slack workspace export `.zip` archive
        archive: PathBuf,
        /// List available channels in the export archive without contacting a relay
        #[arg(long)]
        list_channels: bool,
        /// Slack channel slug to import (e.g. `engineering`)
        #[arg(long)]
        slack_channel: Option<String>,
        /// Existing target Buzz stream channel UUID
        #[arg(long, conflicts_with = "create_channel")]
        channel: Option<Uuid>,
        /// Create a new Buzz stream channel via NIP-29 kind:9007 before importing
        /// (defaults to `private` for Slack private groups, `open` for public channels)
        #[arg(long, conflicts_with_all = ["channel", "resume"])]
        create_channel: Option<String>,
        /// Explicit visibility for `--create-channel` (`open` or `private`)
        #[arg(long, value_enum)]
        visibility: Option<ImportVisibilityArg>,
        /// Explicitly allow importing a private Slack group into an open Buzz channel
        #[arg(long)]
        allow_private_to_open: bool,
        /// Optional existing open import session UUID to resume
        #[arg(long, conflicts_with = "create_channel")]
        resume: Option<Uuid>,
        /// Optional Unix-second upper bound (exclusive): skip messages at or after this timestamp
        #[arg(long)]
        cutoff_before: Option<i64>,
        /// Optional source workspace identifier appended to `source_namespace` (e.g. `T012345`)
        #[arg(long)]
        workspace_id: Option<String>,
        /// Include private channels from `groups.json` (DMs are never read)
        #[arg(long)]
        include_private_groups: bool,
        /// Policy for Slack attachments without an uploaded Blossom URL
        #[arg(long, value_enum, default_value_t = MissingMediaArg::Placeholder)]
        missing_media: MissingMediaArg,
    },
}

/// Local-only `--list-channels` helper (requires no relay connection).
pub fn list_channels_local(
    archive: &std::path::Path,
    include_private_groups: bool,
) -> Result<(), CliError> {
    let mut export = SlackExportZip::open(archive)
        .map_err(|e| CliError::Other(format!("failed to open Slack export zip: {e}")))?;
    let channels = export
        .list_channels(include_private_groups)
        .map_err(|e| CliError::Other(format!("failed to list export channels: {e}")))?;
    let summary: Vec<serde_json::Value> = channels
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "name": c.name,
                "is_private": c.is_private,
                "is_archived": c.is_archived,
                "topic": c.topic.as_ref().map(|t| t.value.as_str()).unwrap_or(""),
                "purpose": c.purpose.as_ref().map(|p| p.value.as_str()).unwrap_or(""),
            })
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&summary).map_err(|e| CliError::Other(e.to_string()))?
    );
    Ok(())
}

pub async fn dispatch(cmd: ImportCmd, client: &BuzzClient) -> Result<(), CliError> {
    match cmd {
        ImportCmd::Slack {
            archive,
            list_channels,
            slack_channel,
            channel,
            create_channel,
            visibility,
            allow_private_to_open,
            resume,
            cutoff_before,
            workspace_id,
            include_private_groups,
            missing_media,
        } => {
            if list_channels {
                return list_channels_local(&archive, include_private_groups);
            }

            if resume.is_some() && create_channel.is_some() {
                return Err(CliError::Usage(
                    "--resume cannot be combined with --create-channel".into(),
                ));
            }
            if channel.is_none() && create_channel.is_none() {
                return Err(CliError::Usage(
                    "specify either --channel <uuid> or --create-channel <name>".into(),
                ));
            }

            let slack_channel_name = slack_channel
                .as_deref()
                .map(|s| s.trim().trim_start_matches('#'))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    CliError::Usage(
                        "--slack-channel <name> is required unless --list-channels is set".into(),
                    )
                })?;

            // Complete ALL local archive reading, conversion, canonical
            // validation, and batch chunking BEFORE performing any remote
            // mutation (`--create-channel` or session start).
            let mut export = SlackExportZip::open(&archive)
                .map_err(|e| CliError::Other(format!("failed to open Slack export zip: {e}")))?;
            let channels = export
                .list_channels(include_private_groups)
                .map_err(|e| CliError::Other(format!("failed to list export channels: {e}")))?;
            let source_channel = channels
                .iter()
                .find(|c| c.name == slack_channel_name)
                .cloned()
                .ok_or_else(|| {
                    CliError::Other(format!(
                        "slack channel {slack_channel_name:?} not found in export archive"
                    ))
                })?;

            // Resolve visibility policy for `--create-channel` before touching the relay.
            let target_create_visibility = if create_channel.is_some() {
                let vis = visibility.unwrap_or(if source_channel.is_private {
                    ImportVisibilityArg::Private
                } else {
                    ImportVisibilityArg::Open
                });
                if source_channel.is_private
                    && vis == ImportVisibilityArg::Open
                    && !allow_private_to_open
                {
                    return Err(CliError::Usage(
                        "refusing to import private Slack group into a new open Buzz channel; \
                         omit `--visibility open` (defaults to private) or pass `--allow-private-to-open`"
                            .into(),
                    ));
                }
                Some(vis)
            } else {
                None
            };

            let maps = export
                .load_lookup_maps(include_private_groups)
                .map_err(|e| CliError::Other(format!("failed to load export metadata: {e}")))?;
            let raw_messages = export
                .load_channel_messages(&source_channel.name)
                .map_err(|e| CliError::Other(format!("failed to read channel messages: {e}")))?;

            let converted = convert_slack_messages(
                raw_messages,
                &maps.user_names,
                &maps.channel_names,
                &SlackConvertOptions {
                    cutoff_before_ts: cutoff_before,
                    missing_media: missing_media.into(),
                    trusted_actor_pubkeys: Default::default(),
                },
            )
            .map_err(|e| CliError::Other(format!("failed to convert Slack messages: {e}")))?;

            let batches = chunk_messages(&converted, MAX_BATCH_MESSAGES, CLIENT_BATCH_BYTE_BUDGET)?;
            // Validate every canonical batch and the session-start request locally
            // BEFORE creating any channel or starting a remote session.
            for (idx, batch_msgs) in batches.iter().enumerate() {
                let probe = CommitImportBatchRequest {
                    seq: (idx as i64) + 1,
                    messages: batch_msgs.clone(),
                };
                validate_batch_request(&probe).map_err(|e| {
                    CliError::Other(format!(
                        "local batch {} failed protocol validation: {e}",
                        probe.seq
                    ))
                })?;
            }

            let source_namespace = match workspace_id.as_deref().map(str::trim) {
                Some(ws) if !ws.is_empty() => format!("slack:{ws}"),
                _ => "slack".to_string(),
            };
            let total_messages = i32::try_from(converted.len()).unwrap_or(i32::MAX);
            let require_private_target = source_channel.is_private && !allow_private_to_open;
            let start_probe = StartImportSessionRequest {
                channel_id: channel.unwrap_or_else(Uuid::new_v4),
                resume_job_id: resume,
                source_namespace: source_namespace.clone(),
                source_channel_id: source_channel.id.clone(),
                source_channel_name: source_channel.name.clone(),
                total_messages,
                require_private_target,
            };
            validate_start_request(&start_probe)
                .map_err(|e| CliError::Usage(format!("invalid import session parameters: {e}")))?;

            // Pre-flight verify the relay advertises `/buzz/v1/imports` in its
            // NIP-11 document BEFORE publishing NIP-29 `kind:9007` or mutating
            // any relay state.
            ensure_relay_supports_channel_import(client).await?;

            let created_channel = create_channel.is_some();
            let target_channel_id = match (channel, create_channel) {
                (Some(id), None) => {
                    if require_private_target {
                        ensure_existing_channel_is_private(client, id).await?;
                    }
                    id
                }
                (None, Some(new_name)) => {
                    let vis = target_create_visibility.unwrap_or(ImportVisibilityArg::Private);
                    let sdk_vis = match vis {
                        ImportVisibilityArg::Open => buzz_sdk::Visibility::Open,
                        ImportVisibilityArg::Private => buzz_sdk::Visibility::Private,
                    };
                    let new_id = Uuid::new_v4();
                    let desc = if source_channel.is_private && vis == ImportVisibilityArg::Open {
                        "Imported Slack channel history".to_string()
                    } else {
                        format!(
                            "Imported Slack history from #{} ({})",
                            source_channel.name, source_channel.id
                        )
                    };
                    let builder = buzz_sdk::build_create_channel(
                        new_id,
                        new_name.trim().trim_start_matches('#'),
                        Some(sdk_vis),
                        Some(buzz_sdk::ChannelKind::Stream),
                        Some(desc.as_str()),
                        None,
                        false,
                        false,
                    )
                    .map_err(|e| CliError::Other(format!("build_create_channel failed: {e}")))?;
                    let event = client.sign_event(builder).await?;
                    client.submit_event(event).await?;
                    eprintln!(
                        "Created {:?} Buzz channel #{new_name} ({new_id}) via NIP-29 kind:9007",
                        vis
                    );
                    new_id
                }
                _ => unreachable!("validated above"),
            };

            let mut session = match start_or_resume_session(
                client,
                &StartImportSessionRequest {
                    channel_id: target_channel_id,
                    resume_job_id: resume,
                    source_namespace: source_namespace.clone(),
                    source_channel_id: source_channel.id.clone(),
                    source_channel_name: source_channel.name.clone(),
                    total_messages,
                    require_private_target,
                },
            )
            .await
            {
                Ok(session) => session,
                Err(err) if created_channel => {
                    return Err(CliError::Other(format!(
                        "{err}; channel {target_channel_id} was already created — retry with: \
                         buzz import slack <archive> --slack-channel {} --channel {target_channel_id}",
                        source_channel.name
                    )));
                }
                Err(err) => return Err(err),
            };

            verify_resume_parity(&session, &source_namespace, &source_channel.id, &batches)?;

            eprintln!(
                "Import session {} started for #{} -> {} ({} messages in {} batches, resume_seq={})",
                session.id,
                source_channel.name,
                target_channel_id,
                converted.len(),
                batches.len(),
                session.last_batch_seq
            );

            if session.retry_after_secs > 0 {
                let wait = session.retry_after_secs.min(MAX_SLEEP_SECS);
                eprintln!("Waiting {wait}s for replica warm-up before streaming batches...");
                tokio::time::sleep(Duration::from_secs(wait)).await;
            }

            let mut total_newly_inserted = 0usize;
            for (idx, batch_msgs) in batches.iter().enumerate() {
                let seq = (idx as i64) + 1;
                if seq <= session.last_batch_seq {
                    continue;
                }
                let batch_req = CommitImportBatchRequest {
                    seq,
                    messages: batch_msgs.clone(),
                };
                let resp = commit_batch_with_retry(
                    client,
                    &mut session,
                    &source_namespace,
                    &source_channel.id,
                    &source_channel.name,
                    total_messages,
                    require_private_target,
                    &batch_req,
                )
                .await
                .map_err(|err| {
                    CliError::Other(format!(
                        "{err}; resume with: buzz import slack <archive> --slack-channel {} \
                         --channel {target_channel_id} --resume {}",
                        source_channel.name, session.id
                    ))
                })?;
                total_newly_inserted += resp.newly_inserted;
                session = resp.session;
                eprintln!(
                    "Committed batch {}/{} ({} imported, {} newly inserted)",
                    seq,
                    batches.len(),
                    session.imported_messages,
                    resp.newly_inserted
                );
            }

            let complete_path = format!("/buzz/v1/imports/jobs/{}/complete", session.id);
            let (status, _, body) = client
                .post_json_raw_authed(&complete_path, &json!({}))
                .await?;
            if !status.is_success() {
                return Err(CliError::Other(format!(
                    "failed to complete import session ({status}): {body}; resume with: \
                     buzz import slack <archive> --slack-channel {} --channel {target_channel_id} \
                     --resume {}",
                    source_channel.name, session.id
                )));
            }
            let completed: ImportSessionResponse = serde_json::from_str(&body)
                .map_err(|e| CliError::Other(format!("invalid completion response: {e}")))?;

            let summary = json!({
                "job_id": completed.id,
                "channel_id": completed.channel_id,
                "source_channel": completed.source_channel_name,
                "status": completed.status,
                "total_messages": completed.total_messages,
                "imported_messages": completed.imported_messages,
                "imported_threads": completed.imported_threads,
                "newly_inserted": total_newly_inserted,
                "batches": batches.len(),
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&summary)
                    .map_err(|e| CliError::Other(e.to_string()))?
            );
            Ok(())
        }
    }
}

/// Validate that a decoded NIP-11 document advertises the bulk channel-import
/// extension and descriptor before mutating relay state.
pub(crate) fn verify_nip11_channel_import_support(
    info: &serde_json::Value,
) -> Result<(), CliError> {
    let extensions = info
        .get("supported_extensions")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
        .unwrap_or_default();
    if !extensions.contains(&REQUIRED_IMPORT_EXTENSION) {
        return Err(CliError::Other(format!(
            "this relay does not support channel imports (missing \"{REQUIRED_IMPORT_EXTENSION}\" in NIP-11 supported_extensions)"
        )));
    }
    if !info
        .get("channel_import")
        .is_some_and(serde_json::Value::is_object)
    {
        return Err(CliError::Other(format!(
            "relay advertises \"{REQUIRED_IMPORT_EXTENSION}\" but has no \"channel_import\" descriptor"
        )));
    }
    Ok(())
}

async fn ensure_relay_supports_channel_import(client: &BuzzClient) -> Result<(), CliError> {
    let raw = client.get_public("/").await?;
    let info: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| CliError::Other(format!("invalid NIP-11 response: {e}")))?;
    verify_nip11_channel_import_support(&info)
}

/// Fail closed unless an existing target channel is explicitly `private` when
/// importing a private Slack group without `--allow-private-to-open`.
async fn ensure_existing_channel_is_private(
    client: &BuzzClient,
    channel_id: Uuid,
) -> Result<(), CliError> {
    let filter = serde_json::json!({
        "kinds": [39000],
        "#d": [channel_id.to_string()],
    });
    let events = client.query_paginated(filter, 1).await?;
    let mut vis: Option<&str> = None;
    if let Some(tags) = events
        .first()
        .and_then(|ev| ev.get("tags"))
        .and_then(|t| t.as_array())
    {
        for tag in tags.iter().filter_map(|t| t.as_array()) {
            match tag.first().and_then(|v| v.as_str()) {
                Some("private") => vis = Some("private"),
                Some("public") => vis = Some("open"),
                _ => {}
            }
        }
    }
    if vis != Some("private") {
        return Err(CliError::Usage(format!(
            "refusing to import private Slack group into channel {channel_id} \
             (visibility={}); use a private Buzz channel or pass `--allow-private-to-open`",
            vis.unwrap_or("unknown")
        )));
    }
    Ok(())
}

/// Verify that a resumed session matches the local source identity, batch
/// count, and last committed batch SHA-256 digest before skipping batches
/// `1..=last_batch_seq`.
pub fn verify_resume_parity(
    session: &ImportSessionResponse,
    source_namespace: &str,
    source_channel_id: &str,
    batches: &[Vec<ImportMessage>],
) -> Result<(), CliError> {
    if session.source_namespace != source_namespace
        || session.source_channel_id != source_channel_id
    {
        return Err(CliError::Other(format!(
            "resumed session {} belongs to {}/{}, not {}/{}",
            session.id,
            session.source_namespace,
            session.source_channel_id,
            source_namespace,
            source_channel_id
        )));
    }
    if session.last_batch_seq < 0 {
        return Err(CliError::Other(
            "resumed session reported a negative last_batch_seq".into(),
        ));
    }
    let local_total_messages =
        i32::try_from(batches.iter().map(Vec::len).sum::<usize>()).unwrap_or(i32::MAX);
    if session.total_messages != local_total_messages {
        return Err(CliError::Other(format!(
            "local export produced {} messages, which does not match resumed session {} \
             expected total ({}); the archive or conversion options changed since the session started",
            local_total_messages, session.id, session.total_messages
        )));
    }
    if session.last_batch_seq == 0 {
        return Ok(());
    }
    let last_seq = session.last_batch_seq as usize;
    if batches.len() < last_seq {
        return Err(CliError::Other(format!(
            "local export produced {} batches, fewer than resumed session cursor {}",
            batches.len(),
            session.last_batch_seq
        )));
    }
    let expected_req = CommitImportBatchRequest {
        seq: session.last_batch_seq,
        messages: batches[last_seq - 1].clone(),
    };
    let local_digest = hex::encode(
        compute_batch_digest(&expected_req)
            .map_err(|e| CliError::Other(format!("failed to hash batch {last_seq}: {e}")))?,
    );
    if session.last_batch_digest.as_deref() != Some(local_digest.as_str()) {
        return Err(CliError::Other(format!(
            "local batch {last_seq} digest does not match resumed session {}; \
             the archive or conversion options changed since the session started",
            session.id
        )));
    }
    Ok(())
}

async fn start_or_resume_session(
    client: &BuzzClient,
    req: &StartImportSessionRequest,
) -> Result<ImportSessionResponse, CliError> {
    let val = serde_json::to_value(req).map_err(|e| CliError::Other(e.to_string()))?;
    let (status, _, body) = client
        .post_json_raw_authed("/buzz/v1/imports/jobs", &val)
        .await?;
    if !status.is_success() {
        return Err(CliError::Other(format!(
            "failed to start import session ({status}): {body}"
        )));
    }
    serde_json::from_str(&body)
        .map_err(|e| CliError::Other(format!("invalid session response: {e}")))
}

#[allow(clippy::too_many_arguments)]
async fn commit_batch_with_retry(
    client: &BuzzClient,
    session: &mut ImportSessionResponse,
    source_namespace: &str,
    source_channel_id: &str,
    source_channel_name: &str,
    total_messages: i32,
    require_private_target: bool,
    req: &CommitImportBatchRequest,
) -> Result<CommitImportBatchResponse, CliError> {
    let val = serde_json::to_value(req).map_err(|e| CliError::Other(e.to_string()))?;
    let path = format!("/buzz/v1/imports/jobs/{}/batches", session.id);

    let mut transient_attempts = 0u32;
    let mut wait_attempts = 0u32;
    loop {
        match client.post_json_raw_authed(&path, &val).await {
            Ok((status, _, body)) if status.is_success() => {
                let parsed: CommitImportBatchResponse = serde_json::from_str(&body)
                    .map_err(|e| CliError::Other(format!("invalid batch ack: {e}")))?;
                return Ok(parsed);
            }
            Ok((StatusCode::TOO_EARLY, retry_after, _)) => {
                wait_attempts += 1;
                if wait_attempts > MAX_BATCH_WAIT_ATTEMPTS {
                    return Err(CliError::Other(format!(
                        "batch {} exceeded warm-up wait budget ({MAX_BATCH_WAIT_ATTEMPTS} attempts)",
                        req.seq
                    )));
                }
                let wait = retry_after.unwrap_or(5).clamp(1, MAX_SLEEP_SECS);
                eprintln!("Session still warming up; waiting {wait}s...");
                tokio::time::sleep(Duration::from_secs(wait)).await;
            }
            Ok((StatusCode::GONE, _, _)) => {
                wait_attempts += 1;
                if wait_attempts > MAX_BATCH_WAIT_ATTEMPTS {
                    return Err(CliError::Other(format!(
                        "batch {} exceeded session-resume wait budget ({MAX_BATCH_WAIT_ATTEMPTS} attempts)",
                        req.seq
                    )));
                }
                eprintln!("Session idle timeout elapsed; re-arming warm-up via resume...");
                *session = start_or_resume_session(
                    client,
                    &StartImportSessionRequest {
                        channel_id: session.channel_id,
                        resume_job_id: Some(session.id),
                        source_namespace: source_namespace.to_string(),
                        source_channel_id: source_channel_id.to_string(),
                        source_channel_name: source_channel_name.to_string(),
                        total_messages,
                        require_private_target,
                    },
                )
                .await?;
                if session.retry_after_secs > 0 {
                    let wait = session.retry_after_secs.min(MAX_SLEEP_SECS);
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                }
            }
            Ok((status, retry_after, body))
                if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() =>
            {
                transient_attempts += 1;
                if transient_attempts > MAX_BATCH_RETRIES {
                    return Err(CliError::Other(format!(
                        "batch {} failed after retries ({status}): {body}",
                        req.seq
                    )));
                }
                let wait = retry_after.unwrap_or(2 * u64::from(transient_attempts));
                tokio::time::sleep(Duration::from_secs(wait.min(60))).await;
            }
            Ok((status, _, body)) => {
                return Err(CliError::Other(format!(
                    "batch {} rejected ({status}): {body}",
                    req.seq
                )));
            }
            Err(err) => {
                transient_attempts += 1;
                if transient_attempts > MAX_BATCH_RETRIES {
                    return Err(err);
                }
                tokio::time::sleep(Duration::from_secs(2 * u64::from(transient_attempts))).await;
            }
        }
    }
}

/// Partition canonical messages into batches bounded by BOTH message count
/// (`max_messages`) and serialized JSON byte size (`max_bytes`), failing
/// closed if any single message exceeds `max_bytes`.
pub fn chunk_messages(
    messages: &[ImportMessage],
    max_messages: usize,
    max_bytes: usize,
) -> Result<Vec<Vec<ImportMessage>>, CliError> {
    const ENVELOPE_OVERHEAD: usize = 64;
    let mut batches: Vec<Vec<ImportMessage>> = Vec::new();
    let mut current: Vec<ImportMessage> = Vec::new();
    let mut current_bytes = ENVELOPE_OVERHEAD;

    for msg in messages {
        let msg_bytes = serde_json::to_vec(msg)
            .map_err(|e| CliError::Other(format!("failed to serialize message: {e}")))?
            .len()
            + 2;
        if ENVELOPE_OVERHEAD.saturating_add(msg_bytes) > max_bytes {
            return Err(CliError::Other(format!(
                "message {:?} ({msg_bytes} bytes) exceeds maximum batch byte limit ({max_bytes})",
                msg.source_message_id
            )));
        }
        if !current.is_empty()
            && (current.len() >= max_messages
                || current_bytes.saturating_add(msg_bytes) > max_bytes)
        {
            batches.push(std::mem::take(&mut current));
            current_bytes = ENVELOPE_OVERHEAD;
        }
        current.push(msg.clone());
        current_bytes = current_bytes.saturating_add(msg_bytes);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    Ok(batches)
}

#[cfg(test)]
mod tests {
    use buzz_import::ImportAuthor;

    use super::*;

    fn mk_msg(id: &str, size: usize) -> ImportMessage {
        ImportMessage {
            source_message_id: id.to_string(),
            created_at: 1_700_000_000,
            created_at_ms: None,
            author: ImportAuthor {
                source_id: "U1".to_string(),
                display_name: "Alice".to_string(),
                trusted_actor_pubkey: None,
            },
            content: "x".repeat(size),
            parent_source_message_id: None,
            broadcast: false,
            attachments: Vec::new(),
            reactions: Vec::new(),
            is_synthetic_stub: false,
        }
    }

    #[test]
    fn chunk_messages_respects_count_byte_limits_and_rejects_oversized_singleton() {
        let msgs: Vec<ImportMessage> = (0..5).map(|i| mk_msg(&format!("m{i}"), 100)).collect();
        let by_count = chunk_messages(&msgs, 2, 100_000).unwrap();
        assert_eq!(by_count.len(), 3);
        assert_eq!(by_count[0].len(), 2);
        assert_eq!(by_count[1].len(), 2);
        assert_eq!(by_count[2].len(), 1);

        let by_bytes = chunk_messages(&msgs, 500, 450).unwrap();
        assert!(by_bytes.len() >= 3);
        assert_eq!(by_bytes.iter().map(Vec::len).sum::<usize>(), 5);

        let giant = vec![mk_msg("giant", 1000)];
        assert!(chunk_messages(&giant, 500, 500).is_err());
    }

    #[test]
    fn verify_resume_parity_rejects_changed_archive_or_shorter_batches() {
        let b1 = vec![mk_msg("m1", 10)];
        let b2 = vec![mk_msg("m2", 10)];
        let req1 = CommitImportBatchRequest {
            seq: 1,
            messages: b1.clone(),
        };
        let digest1 = hex::encode(compute_batch_digest(&req1).unwrap());

        let mut session = ImportSessionResponse {
            id: Uuid::new_v4(),
            channel_id: Uuid::new_v4(),
            source_namespace: "slack".into(),
            source_channel_id: "C1".into(),
            source_channel_name: "eng".into(),
            status: "active".into(),
            require_private_target: false,
            warm_until: 0,
            retry_after_secs: 0,
            session_expires_at: None,
            last_batch_seq: 1,
            last_batch_digest: Some(digest1),
            total_messages: 2,
            imported_messages: 1,
            imported_threads: 0,
            max_batch_messages: MAX_BATCH_MESSAGES,
            max_batch_bytes: MAX_BATCH_BYTES,
            created_at: 0,
            updated_at: 0,
            completed_at: None,
        };

        assert!(verify_resume_parity(&session, "slack", "C1", &[b1.clone(), b2.clone()]).is_ok());

        // Modified batch 1 content must fail digest check.
        let modified = vec![mk_msg("m1-changed", 10)];
        assert!(verify_resume_parity(&session, "slack", "C1", &[modified, b2]).is_err());

        // Shortened export ending right at the committed cursor (same batch 1 digest,
        // fewer total messages) must fail so resume cannot silently finalize a partial import.
        assert!(verify_resume_parity(&session, "slack", "C1", std::slice::from_ref(&b1)).is_err());

        // Mismatched source channel must fail.
        assert!(verify_resume_parity(&session, "slack", "C2", std::slice::from_ref(&b1)).is_err());

        // Fewer batches than cursor must fail.
        session.last_batch_seq = 2;
        session.total_messages = 1;
        assert!(verify_resume_parity(&session, "slack", "C1", &[b1]).is_err());
    }

    #[test]
    fn verify_nip11_channel_import_support_requires_extension_and_descriptor() {
        let valid = json!({
            "supported_extensions": ["buzz-v1-channel-import"],
            "channel_import": {
                "version": 1,
                "max_batch_messages": 500,
                "max_batch_bytes": 2_097_152,
                "warmup_seconds": 30
            }
        });
        assert!(verify_nip11_channel_import_support(&valid).is_ok());

        let missing_ext = json!({
            "supported_extensions": ["buzz-v1-thread-follow"],
            "channel_import": { "version": 1 }
        });
        assert!(verify_nip11_channel_import_support(&missing_ext).is_err());

        let missing_desc = json!({
            "supported_extensions": ["buzz-v1-channel-import"]
        });
        assert!(verify_nip11_channel_import_support(&missing_desc).is_err());
    }
}
