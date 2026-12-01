//! Read-only observation of current upload tickets.

use anyhow::Result;
use buzz_db::{deletion::MediaUploadActivity, Db, DbConfig};

/// Inspect media upload activity without waiting, polling, or deleting data.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Human public key (hex or npub); includes community-scoped owned agents.
    #[arg(long, value_parser = buzz_db::user_deletion::normalize_user_deletion_pubkey)]
    pub pubkey: String,
}

/// Evidence from this invocation only; never a substitute for persistent gating.
#[derive(Debug, serde::Serialize)]
pub struct MediaDrainReport {
    /// Canonical human identity inspected.
    pub pubkey: String,
    /// This check covers media uploads only.
    pub scope: &'static str,
    /// No active or unattributed uploads were observed.
    pub drained: bool,
    /// Additional communities with blocking tickets were omitted.
    pub truncated: bool,
    /// Per-community counts; unrelated attributed uploads are excluded.
    pub activity: Vec<MediaUploadActivity>,
}

pub(super) async fn observe(db: &Db, pubkey: &str) -> Result<MediaDrainReport> {
    let pubkey = buzz_db::user_deletion::normalize_user_deletion_pubkey(pubkey)?;
    let (activity, truncated) = db
        .deletion_store()
        .user_media_upload_activity(&pubkey)
        .await?;
    Ok(MediaDrainReport {
        pubkey,
        scope: "media_upload",
        drained: activity.is_empty(),
        activity,
        truncated,
    })
}

/// Run the read-only command. Busy returns a nonzero result with JSON evidence.
pub async fn run(args: Args) -> Result<i32> {
    let db = Db::connect_cold_start(
        DbConfig {
            database_url: crate::required_env("DATABASE_URL")?,
            max_connections: 1,
            min_connections: 0,
            default_transaction_read_only: true,
            ..DbConfig::default()
        },
        "user_media_drain",
    )
    .await?;
    let report = observe(&db, &args.pubkey).await?;
    crate::print_json(&report)?;
    Ok(i32::from(!report.drained))
}

#[cfg(test)]
#[path = "wait_for_draining_postgres_tests.rs"]
mod postgres_tests;
