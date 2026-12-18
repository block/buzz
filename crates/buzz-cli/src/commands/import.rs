//! `buzz import` — stream standard external chat exports (e.g. Slack `.zip`) into
//! Buzz channels using the relay's `/buzz/v1/imports` bulk session API.

use std::path::PathBuf;
use std::time::Duration;

use buzz_import::slack::{convert_slack_messages, MissingMediaPolicy, SlackConvertOptions};
use buzz_import::slack_zip::SlackExportZip;
use buzz_import::{
    CommitImportBatchRequest, CommitImportBatchResponse, ImportMessage, ImportSessionResponse,
    StartImportSessionRequest, MAX_BATCH_BYTES, MAX_BATCH_MESSAGES,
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
        /// Create a new open Buzz stream channel via NIP-29 kind:9007 before importing
        #[arg(long, conflicts_with = "channel")]
        create_channel: Option<String>,
        /// Optional existing open import session UUID to resume
        #[arg(long)]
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
            resume,
            cutoff_before,
            workspace_id,
            include_private_groups,
            missing_media,
        } => {
            let mut export = SlackExportZip::open(&archive)
                .map_err(|e| CliError::Other(format!("failed to open Slack export zip: {e}")))?;

            let channels = export
                .list_channels(include_private_groups)
                .map_err(|e| CliError::Other(format!("failed to list export channels: {e}")))?;

            if list_channels {
                let summary: Vec<serde_json::Value> = channels
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "name": c.name,
                            "is_archived": c.is_archived,
                            "topic": c.topic.as_ref().map(|t| t.value.as_str()).unwrap_or(""),
                            "purpose": c.purpose.as_ref().map(|p| p.value.as_str()).unwrap_or(""),
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&summary)
                        .map_err(|e| CliError::Other(e.to_string()))?
                );
                return Ok(());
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

            let source_channel = channels
                .iter()
                .find(|c| c.name == slack_channel_name)
                .cloned()
                .ok_or_else(|| {
                    CliError::Other(format!(
                        "slack channel {slack_channel_name:?} not found in export archive"
                    ))
                })?;

            let target_channel_id = match (channel, create_channel) {
                (Some(id), None) => id,
                (None, Some(new_name)) => {
                    let new_id = Uuid::new_v4();
                    let desc = format!(
                        "Imported Slack history from #{} ({})",
                        source_channel.name, source_channel.id
                    );
                    let builder = buzz_sdk::build_create_channel(
                        new_id,
                        new_name.trim().trim_start_matches('#'),
                        Some(buzz_sdk::Visibility::Open),
                        Some(buzz_sdk::ChannelKind::Stream),
                        Some(desc.as_str()),
                        None,
                        false,
                        false,
                    )
                    .map_err(|e| CliError::Other(format!("build_create_channel failed: {e}")))?;
                    let event = client.sign_event(builder).await?;
                    client.submit_event(event).await?;
                    eprintln!("Created Buzz channel #{new_name} ({new_id}) via NIP-29 kind:9007");
                    new_id
                }
                _ => {
                    return Err(CliError::Usage(
                        "specify either --channel <uuid> or --create-channel <name>".into(),
                    ));
                }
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

            let source_namespace = match workspace_id.as_deref().map(str::trim) {
                Some(ws) if !ws.is_empty() => format!("slack:{ws}"),
                _ => "slack".to_string(),
            };

            let batches = chunk_messages(&converted, MAX_BATCH_MESSAGES, CLIENT_BATCH_BYTE_BUDGET);
            let total_messages = i32::try_from(converted.len()).unwrap_or(i32::MAX);

            let mut session = start_or_resume_session(
                client,
                &StartImportSessionRequest {
                    channel_id: target_channel_id,
                    resume_job_id: resume,
                    source_namespace: source_namespace.clone(),
                    source_channel_id: source_channel.id.clone(),
                    source_channel_name: source_channel.name.clone(),
                    total_messages,
                },
            )
            .await?;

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
                eprintln!(
                    "Waiting {}s for replica warm-up before streaming batches...",
                    session.retry_after_secs
                );
                tokio::time::sleep(Duration::from_secs(session.retry_after_secs)).await;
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
                    &batch_req,
                )
                .await?;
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
                    "failed to complete import session ({status}): {body}"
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

async fn commit_batch_with_retry(
    client: &BuzzClient,
    session: &mut ImportSessionResponse,
    source_namespace: &str,
    source_channel_id: &str,
    source_channel_name: &str,
    total_messages: i32,
    req: &CommitImportBatchRequest,
) -> Result<CommitImportBatchResponse, CliError> {
    let val = serde_json::to_value(req).map_err(|e| CliError::Other(e.to_string()))?;
    let path = format!("/buzz/v1/imports/jobs/{}/batches", session.id);

    let mut transient_attempts = 0u32;
    loop {
        match client.post_json_raw_authed(&path, &val).await {
            Ok((status, _, body)) if status.is_success() => {
                let parsed: CommitImportBatchResponse = serde_json::from_str(&body)
                    .map_err(|e| CliError::Other(format!("invalid batch ack: {e}")))?;
                return Ok(parsed);
            }
            Ok((StatusCode::TOO_EARLY, retry_after, _)) => {
                let wait = retry_after.unwrap_or(5).clamp(1, 90);
                eprintln!("Session still warming up; waiting {wait}s...");
                tokio::time::sleep(Duration::from_secs(wait)).await;
            }
            Ok((StatusCode::GONE, _, _)) => {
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
                    },
                )
                .await?;
                if session.retry_after_secs > 0 {
                    tokio::time::sleep(Duration::from_secs(session.retry_after_secs)).await;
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
/// (`max_messages`) and estimated serialized JSON byte size (`max_bytes`).
pub fn chunk_messages(
    messages: &[ImportMessage],
    max_messages: usize,
    max_bytes: usize,
) -> Vec<Vec<ImportMessage>> {
    let mut batches: Vec<Vec<ImportMessage>> = Vec::new();
    let mut current: Vec<ImportMessage> = Vec::new();
    let mut current_bytes = 64usize; // envelope overhead

    for msg in messages {
        let msg_bytes = serde_json::to_vec(msg).map(|v| v.len() + 2).unwrap_or(1024);
        if !current.is_empty()
            && (current.len() >= max_messages
                || current_bytes.saturating_add(msg_bytes) > max_bytes)
        {
            batches.push(std::mem::take(&mut current));
            current_bytes = 64;
        }
        current.push(msg.clone());
        current_bytes = current_bytes.saturating_add(msg_bytes);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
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
    fn chunk_messages_respects_count_and_byte_limits() {
        let msgs: Vec<ImportMessage> = (0..5).map(|i| mk_msg(&format!("m{i}"), 100)).collect();
        let by_count = chunk_messages(&msgs, 2, 100_000);
        assert_eq!(by_count.len(), 3);
        assert_eq!(by_count[0].len(), 2);
        assert_eq!(by_count[1].len(), 2);
        assert_eq!(by_count[2].len(), 1);

        let by_bytes = chunk_messages(&msgs, 500, 450);
        assert!(by_bytes.len() >= 3);
        assert_eq!(by_bytes.iter().map(Vec::len).sum::<usize>(), 5);
    }
}
