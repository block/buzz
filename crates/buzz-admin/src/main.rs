#![deny(unsafe_code)]

//! Buzz instance administration CLI.
//!
//! # Member management (NIP-43)
//!
//! ## Why only kind:13534 (membership list), not kind:8000/8001 (deltas)
//!
//! CLI intentionally does not emit kind 8000/8001 deltas —
//! `publish_nip43_delta` is in-process-only (no Redis hop), so a sidecar call
//! stores but never pushes. The 13534 list snapshot is the authoritative roster
//! and rides Redis to live clients. Do not wire a delta call that passes
//! in-process tests and silently no-ops in the deployed `compose exec` path.
//!
//! ## Where the list is written
//!
//! `buzz-db` writes the kind:13534 list in the same transaction as the
//! membership change, under the per-community list lock, with a `created_at`
//! past every earlier list's. Concurrent CLI processes therefore serialize in
//! the database; the CLI only pushes the committed list to Redis.

// Test code may use the production bans in clippy.toml.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_macros))]

mod backfills;
mod channel_owner;
mod clean_gin;
mod communities;
mod deletions;
mod media_backfill;
mod membership_policy;
mod mentionable_groups;
mod nip_fi;
mod nip_fi_policy;
mod search_index;
mod tune_gin;
mod user_deletions;

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use buzz_core::tenant::{relay_url_authority, TenantContext};
use buzz_db::{
    partition::{PartitionAuditOutcome, PartitionAuditReport},
    Db, DbConfig, Scope, SessionIdentity,
};
use buzz_media::{BucketSnapshot, MediaConfig, MediaStorage, S3AddressingStyle, SweepError};
use buzz_pubsub::{EventTopic, PubSubManager};
use clap::{Parser, Subcommand};
use nostr::{EventBuilder, Keys, Kind, Tag};
use serde::Serialize;
use tracing::warn;

#[derive(Parser)]
#[command(name = "buzz-admin", about = "Buzz instance administration")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Add a pubkey to the relay membership list.
    ///
    /// Accepts a bech32 npub or 64-char hex pubkey. After inserting the DB row,
    /// publishes a kind:13534 membership roster via Redis so live clients see
    /// the updated list immediately. Does not join the member to the
    /// community's default (`auto_join`) channels: the relay does that on an
    /// invite claim or a kind:9030 add, which this command bypasses.
    AddMember {
        /// Nostr public key — bech32 npub or 64-char hex.
        #[arg(long)]
        pubkey: String,

        /// Role: "admin" or "member" (default: member). Cannot be "owner" —
        /// use RELAY_OWNER_PUBKEY config to set the relay owner.
        #[arg(long, default_value = "member")]
        role: String,
    },
    /// Remove a pubkey from the relay membership list.
    ///
    /// Accepts a bech32 npub or 64-char hex pubkey. After removing the DB row,
    /// publishes a kind:13534 membership roster via Redis. Cannot remove the
    /// relay owner — change RELAY_OWNER_PUBKEY config instead.
    RemoveMember {
        /// Nostr public key — bech32 npub or 64-char hex.
        #[arg(long)]
        pubkey: String,

        /// Only remove if the member's current role matches this value.
        /// Omit to remove regardless of role.
        #[arg(long)]
        role: Option<String>,
    },
    /// Rewrite the community's kind:13534 membership list from the stored
    /// members and push it to live clients.
    ///
    /// Membership changes write the list themselves; this repairs a list that
    /// is missing or stale (membership turned on after running without it, a
    /// manual `relay_members` edit, a restore).
    RepublishMembers,
    /// List all relay members.
    ListMembers,
    /// Build the stored rows `GET /buzz/v1/me/activity` reads, so a person's
    /// first read does not have to: every conversation's latest message, and
    /// that of every thread with a reply in the last 30 days.
    ///
    /// Run once per community after every relay runs the release that keeps
    /// these rows, and after `scripts/maintenance/backfill-activity.sql`.
    /// Safe while the relay serves, and safe to run again: it rebuilds only
    /// rows that are missing or behind.
    WarmActivity,
    /// Generate a new Nostr keypair (for bootstrapping).
    GenerateKey,
    /// Run pending database migrations.
    Migrate,
    /// Compute one complete S3 storage snapshot and persist it for relay readers.
    StorageSnapshot {
        /// Abort before folding a page that would exceed this object count.
        #[arg(long, default_value_t = 10_000_000)]
        max_objects: u64,
    },
    /// Run the partition catalog audit using a read-only database session.
    PartitionAudit {
        /// Future months to include in the coverage check.
        #[arg(long, default_value_t = buzz_db::partition::PARTITION_MANAGER_MONTHS_AHEAD)]
        months_ahead: u32,
    },
    /// Flush GIN pending lists on the writer, one bounded transaction per leaf.
    CleanGinPendingLists(clean_gin::CleanGinArgs),
    /// Tune GIN storage parameters (`gin_pending_list_limit`, `fastupdate`), one bounded transaction per leaf.
    TuneGinIndex(tune_gin::TuneGinArgs),
    /// Verify this relay community's audit hash chain from its first entry
    /// and print its head. Record the head elsewhere: a later run that
    /// reports an earlier head means entries were cut from the end.
    AuditVerify,
    /// Inspect deployment-wide Buzz product feedback.
    ProductFeedback {
        #[command(subcommand)]
        command: ProductFeedbackCommand,
    },
    /// Reversible whole-community lifecycle controls.
    Communities {
        #[command(subcommand)]
        command: communities::CommunitiesCommand,
    },
    /// NIP-FI community issuer bindings.
    NipFi {
        #[command(subcommand)]
        command: nip_fi::NipFiCommand,
    },
    /// Change or inspect a community stored NIP-FI requirement.
    NipFiPolicy(nip_fi_policy::Args),
    /// Open or close a community to non-members, or inspect it.
    MembershipPolicy(membership_policy::Args),
    /// Inspect and control operator-managed data backfills.
    Backfills(backfills::Args),
    /// Make a person an owner of a channel (relay operators only).
    ChannelOwner(channel_owner::Args),
    /// Durable CLI-only whole-community deletion control plane.
    Deletions {
        #[command(subcommand)]
        command: deletions::DeletionsCommand,
    },
    /// List, start, abort, promote, replace or retire the deployment's
    /// OpenSearch message index generations.
    SearchIndex {
        #[command(subcommand)]
        command: search_index::SearchIndexCommand,
    },
    /// Import retained S3 upload records for deletion lookups across all communities.
    MediaBackfill {
        #[command(subcommand)]
        command: media_backfill::Command,
    },
    /// Preview real user memberships or manage synthetic user-deletion requests.
    UserDeletions {
        #[command(subcommand)]
        command: user_deletions::UserDeletionsCommand,
    },
    /// Emit missing kind:39000/39001/39002 channel discovery events, or
    /// republish only a targeted channel's kind:39002 roster.
    ///
    /// Without `--channel`, only channels missing discovery metadata are
    /// reconciled. With `--channel`, only that channel's member snapshot is
    /// replaced; canonical metadata and admin events remain untouched.
    ReconcileChannels {
        /// Optional channel UUID to force-republish.
        #[arg(long)]
        channel: Option<String>,

        /// Relay private key (hex) for signing events. Falls back to the
        /// BUZZ_RELAY_PRIVATE_KEY env var; one of them is required.
        #[arg(long)]
        relay_key: Option<String>,
    },
    /// Bring every group's kind:39000 `mentionable` flag in line with the
    /// relay's `BUZZ_MENTIONABLE_GROUPS` switch.
    ///
    /// Run it once, after the old relay pods of a rollout have drained, when
    /// the switch is turned on or back off: the flag is written into
    /// kind:39000 when the event is written, so earlier snapshots keep the old
    /// value until then. It rewrites only kind:39000, and only for groups
    /// whose snapshot disagrees, so running it again repairs just what a
    /// failed run left. Exits non-zero if any group could not be rewritten.
    ReconcileMentionableGroups {
        /// The value the relay runs with now: `true` publishes stored
        /// mentionable groups as mentionable, `false` publishes none.
        #[arg(long, action = clap::ArgAction::Set)]
        mentionable_groups: bool,

        /// Relay private key (hex) for signing events. Falls back to the
        /// BUZZ_RELAY_PRIVATE_KEY env var; one of them is required.
        #[arg(long)]
        relay_key: Option<String>,
    },
}

#[derive(Subcommand)]
enum ProductFeedbackCommand {
    /// List feedback across every community as JSON.
    List {
        /// Maximum records to return.
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=1000))]
        limit: u16,
    },
}

/// JSON log subscriber. Without `RUST_LOG`, it keeps warnings from the
/// operator's own crates, the community deletion purge's per-batch progress,
/// and errors from everything else.
fn log_subscriber<W>(rust_log: Option<&str>, writer: W) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .json()
        .with_writer(writer)
        .with_env_filter(tracing_subscriber::EnvFilter::new(rust_log.unwrap_or(
            "error,buzz_admin=warn,buzz_db=warn,buzz_db::store::deletion=info,buzz_deletion=warn",
        )))
        .finish()
}

#[tokio::main]
async fn main() {
    // Install the ring CryptoProvider for rustls. The workspace redis TLS
    // feature compiles both aws-lc-rs and ring in transitively, so rustls can't
    // auto-select a provider and would panic on the first rediss:// (ElastiCache)
    // Redis TLS connection without this. Mirrors buzz-relay's main().
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("failed to install rustls crypto provider");

    // Logs go to stderr as JSON, so commands that print JSON results keep
    // stdout clean. Without a subscriber, warnings such as a deletion request
    // blocked at claim would be dropped.
    tracing_subscriber::util::SubscriberInitExt::init(log_subscriber(
        std::env::var("RUST_LOG").ok().as_deref(),
        std::io::stderr,
    ));

    let cli = Cli::parse();

    let code = match run(cli).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            5
        }
    };
    std::process::exit(code);
}

async fn run(cli: Cli) -> Result<i32> {
    match cli.command {
        Command::GenerateKey => {
            let keys = Keys::generate();
            println!("Public key:  {}", keys.public_key().to_hex());
            println!("Secret key:  {}", keys.secret_key().display_secret());
            println!("\nSet BUZZ_PRIVATE_KEY to the secret key to use this identity.");
            Ok(0)
        }
        Command::Migrate => {
            let db = connect_db().await?;
            db.migrate().await?;
            println!("Database migrations complete.");
            Ok(0)
        }
        Command::StorageSnapshot { max_objects } => cmd_storage_snapshot(max_objects).await,
        Command::PartitionAudit { months_ahead } => cmd_partition_audit(months_ahead).await,
        Command::CleanGinPendingLists(args) => clean_gin::run(args).await,
        Command::TuneGinIndex(args) => tune_gin::run(args).await,
        Command::AuditVerify => cmd_audit_verify().await,
        Command::AddMember { pubkey, role } => cmd_add_member(pubkey, role).await,
        Command::RemoveMember { pubkey, role } => cmd_remove_member(pubkey, role).await,
        Command::RepublishMembers => cmd_republish_members().await,
        Command::ListMembers => cmd_list_members().await,
        Command::WarmActivity => cmd_warm_activity().await,
        Command::ProductFeedback {
            command: ProductFeedbackCommand::List { limit },
        } => cmd_list_product_feedback(limit).await,
        Command::Communities { command } => communities::run(command).await,
        Command::Deletions { command } => deletions::run(command).await,
        Command::MediaBackfill { command } => media_backfill::run(command)
            .await
            .map_err(|e| anyhow::anyhow!("{e:#}")),
        Command::UserDeletions { command } => user_deletions::run(command).await,
        Command::SearchIndex { command } => search_index::run(command).await,
        Command::NipFi { command } => nip_fi::run(command).await,
        // Retain transport/file causes for this operator command without changing
        // the diagnostics of other admin commands. Key parse errors are redacted.
        Command::MembershipPolicy(args) => membership_policy::run(args)
            .await
            .map_err(|e| anyhow::anyhow!("{e:#}")),
        Command::Backfills(args) => backfills::run(args)
            .await
            .map_err(|e| anyhow::anyhow!("{e:#}")),
        Command::ChannelOwner(args) => channel_owner::run(args)
            .await
            .map_err(|e| anyhow::anyhow!("{e:#}")),
        Command::NipFiPolicy(args) => nip_fi_policy::run(args)
            .await
            .map_err(|e| anyhow::anyhow!("{e:#}")),
        Command::ReconcileChannels { channel, relay_key } => {
            reconcile_channels(channel, relay_key).await?;
            Ok(0)
        }
        Command::ReconcileMentionableGroups {
            mentionable_groups,
            relay_key,
        } => reconcile_mentionable_groups(mentionable_groups, relay_key).await,
    }
}

/// One session: the worker detaches its lock-owning connection, and the
/// cold-start pool opens no idle replacements while it scans S3.
fn storage_snapshot_db_config(base: DbConfig) -> DbConfig {
    DbConfig {
        max_connections: 1,
        ..base
    }
}

async fn cmd_storage_snapshot(max_objects: u64) -> Result<i32> {
    let max_objects_db = i64::try_from(max_objects)
        .map_err(|_| anyhow::anyhow!("--max-objects must be at most {}", i64::MAX))?;
    if max_objects == 0 {
        return Err(anyhow::anyhow!("--max-objects must be greater than zero"));
    }

    let db = Db::connect_cold_start(
        storage_snapshot_db_config(db_config_from_env()),
        "storage_snapshot",
    )
    .await?;
    let mut leader = db.try_lock_storage_accounting().await?.ok_or_else(|| {
        anyhow::anyhow!("another storage-snapshot worker already holds the lease")
    })?;
    let storage = Arc::new(MediaStorage::new(&storage_config_from_env()?)?);
    let code_sha =
        std::env::var("BUZZ_STORAGE_SNAPSHOT_CODE_SHA").unwrap_or_else(|_| "unknown".to_string());
    if code_sha.is_empty() || code_sha.len() > 128 {
        return Err(anyhow::anyhow!(
            "BUZZ_STORAGE_SNAPSHOT_CODE_SHA must contain 1 to 128 bytes"
        ));
    }

    println!(
        "{}",
        serde_json::json!({
            "event": "storage_snapshot_started",
            "max_objects": max_objects,
            "code_sha": code_sha,
        })
    );
    let run_started = Instant::now();
    let listed_objects = Arc::new(AtomicU64::new(0));
    let fold = buzz_media::fold_bucket_listing(max_objects, move |token| {
        let storage = Arc::clone(&storage);
        let listed_objects = Arc::clone(&listed_objects);
        async move {
            let page = storage.list_page(token, 1000).await?;
            let page_objects = u64::try_from(page.objects.len()).unwrap_or(u64::MAX);
            let before = listed_objects.fetch_add(page_objects, Ordering::Relaxed);
            let after = before.saturating_add(page_objects);
            if before / 100_000 != after / 100_000 {
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "storage_snapshot_progress",
                        "listed_objects": after,
                        "max_objects": max_objects,
                    })
                );
            }
            Ok(page)
        }
    });
    let snapshot_code_sha = code_sha.clone();
    let persisted = persist_completed_fold(fold, move |encoded, duration_ms| async move {
        leader
            .save_snapshot(&encoded, duration_ms, max_objects_db, &snapshot_code_sha)
            .await?;
        Ok(())
    })
    .await;
    let (snapshot, duration_ms) = match persisted {
        Ok(completed) => completed,
        Err(error) => {
            println!(
                "{}",
                serde_json::json!({
                    "event": "storage_snapshot_failed",
                    "duration_ms": i64::try_from(run_started.elapsed().as_millis()).unwrap_or(i64::MAX),
                    "max_objects": max_objects,
                    "code_sha": code_sha,
                    "error": error.to_string(),
                })
            );
            return Err(error);
        }
    };
    println!(
        "{}",
        serde_json::json!({
            "event": "storage_snapshot_completed",
            "duration_ms": duration_ms,
            "listed_objects": snapshot.physical_objects,
            "listed_bytes": snapshot.physical_bytes,
            "logical_objects": snapshot.logical_objects,
            "logical_bytes": snapshot.logical_bytes,
            "max_objects": max_objects,
            "code_sha": code_sha,
        })
    );
    Ok(0)
}

async fn persist_completed_fold<FoldFuture, Persist, PersistFuture>(
    fold: FoldFuture,
    persist: Persist,
) -> Result<(BucketSnapshot, i64)>
where
    FoldFuture: Future<Output = std::result::Result<BucketSnapshot, SweepError>>,
    Persist: FnOnce(serde_json::Value, i64) -> PersistFuture,
    PersistFuture: Future<Output = Result<()>>,
{
    let started = Instant::now();
    let snapshot = fold.await?;
    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let encoded = serde_json::to_value(&snapshot)?;
    persist(encoded, duration_ms).await?;
    Ok((snapshot, duration_ms))
}

fn storage_config_from_env() -> Result<MediaConfig> {
    let required = |name: &str| {
        std::env::var(name).map_err(|_| anyhow::anyhow!("{name} must be set for storage-snapshot"))
    };
    let addressing_style = std::env::var("BUZZ_S3_ADDRESSING_STYLE")
        .unwrap_or_else(|_| "path".to_string())
        .parse::<S3AddressingStyle>()
        .map_err(anyhow::Error::msg)?;
    Ok(MediaConfig {
        s3_endpoint: std::env::var("BUZZ_S3_ENDPOINT").unwrap_or_default(),
        s3_access_key: std::env::var("BUZZ_S3_ACCESS_KEY").unwrap_or_default(),
        s3_secret_key: std::env::var("BUZZ_S3_SECRET_KEY").unwrap_or_default(),
        s3_bucket: required("BUZZ_S3_BUCKET")?,
        s3_region: std::env::var("BUZZ_S3_REGION").unwrap_or_else(|_| "us-east-1".to_string()),
        s3_addressing_style: addressing_style,
        max_image_bytes: 1,
        max_gif_bytes: 1,
        max_video_bytes: 1,
        max_video_duration_secs: 1800,
        max_file_bytes: 1,
        public_base_url: "http://storage-snapshot.invalid/media".to_string(),
        upload_records_enabled: false,
        upload_ip_header: None,
        upload_port_header: None,
    })
}

#[derive(Serialize)]
struct PartitionAuditOutput {
    schema_version: u32,
    mode: &'static str,
    source_sha: &'static str,
    build_id: &'static str,
    build_url: &'static str,
    outcome: PartitionAuditOutcome,
    months_ahead: u32,
    identity: SessionIdentity,
    report: PartitionAuditReport,
}

async fn cmd_partition_audit(months_ahead: u32) -> Result<i32> {
    let db_url = std::env::var("DATABASE_URL")
        .map_err(|_| anyhow::anyhow!("DATABASE_URL is required for partition-audit"))?;
    let config = DbConfig {
        database_url: db_url,
        max_connections: 1,
        min_connections: 1,
        statement_timeout_ms: 30_000,
        default_transaction_read_only: true,
        ..DbConfig::default()
    };
    let db = Db::new(&config).await?;
    let identity = db.session_identity().await?;
    if !identity.is_read_only() {
        anyhow::bail!("partition-audit connection is not read-only");
    }

    let report = db.audit_partitions_report(months_ahead).await;
    let outcome = report.outcome();
    let code = partition_audit_exit_code(outcome);
    println!(
        "{}",
        serde_json::to_string_pretty(&PartitionAuditOutput {
            schema_version: 1,
            mode: "read_only",
            source_sha: option_env!("BUZZ_SOURCE_SHA").unwrap_or("unknown"),
            build_id: option_env!("BUZZ_BUILD_ID").unwrap_or("local"),
            build_url: option_env!("BUZZ_BUILD_URL").unwrap_or("unknown"),
            outcome,
            months_ahead,
            identity,
            report,
        })?
    );
    Ok(code)
}

/// Exit 0 with the head when the chain verifies, 2 when it is broken.
async fn cmd_audit_verify() -> Result<i32> {
    let db = connect_db().await?;
    let tenant = resolve_admin_tenant(&db).await?;
    let audit =
        buzz_audit::AuditService::new(buzz_db::AuditLog::connect(&db_config_from_env()).await?);
    let (code, report) = match audit.verify_from_genesis(tenant.community()).await {
        Ok(head) => (
            0,
            serde_json::json!({"verified": true, "head": head.map(|(seq, hash)| serde_json::json!({
                "seq": seq, "hash": hex::encode(hash),
            }))}),
        ),
        Err(
            e @ (buzz_audit::AuditError::ChainViolation { .. }
            | buzz_audit::AuditError::HashMismatch { .. }),
        ) => (
            2,
            serde_json::json!({"verified": false, "error": e.to_string()}),
        ),
        Err(e) => return Err(e.into()),
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(code)
}

/// Exit nonzero only when the audit is incomplete or a table cannot serve.
fn partition_audit_exit_code(outcome: PartitionAuditOutcome) -> i32 {
    match outcome {
        PartitionAuditOutcome::Error => 5,
        PartitionAuditOutcome::Unsafe => 2,
        PartitionAuditOutcome::Degraded | PartitionAuditOutcome::Ok => 0,
    }
}

async fn cmd_add_member(pubkey_arg: String, role: String) -> Result<i32> {
    if let Err(msg) = validate_role(&role) {
        eprintln!("error: {msg}");
        return Ok(1);
    }

    let pubkey_hex = match parse_pubkey_hex(&pubkey_arg) {
        Ok(h) => h,
        Err(msg) => {
            eprintln!("error: {msg}");
            return Ok(1);
        }
    };

    let (db, pubsub, relay_keypair) = connect_member_services().await?;

    let tenant = resolve_admin_tenant(&db).await?;
    let write = match db
        .add_relay_member(
            Scope::Home(tenant.community()),
            &pubkey_hex,
            &role,
            None,
            &relay_keypair,
        )
        .await
    {
        Ok(write) => write,
        Err(e) => {
            eprintln!("error: DB write failed: {e}");
            return Ok(5);
        }
    };
    if write.outcome {
        println!("added {pubkey_hex} as {role}");
    } else {
        println!("already a member: {pubkey_hex} (no change)");
    }
    fan_out_membership_list(&pubsub, &tenant, write.snapshot).await;

    Ok(0)
}

async fn cmd_remove_member(pubkey_arg: String, role_filter: Option<String>) -> Result<i32> {
    if let Some(ref role) = role_filter {
        if let Err(msg) = validate_role(role) {
            eprintln!("error: {msg}");
            return Ok(1);
        }
    }

    let pubkey_hex = match parse_pubkey_hex(&pubkey_arg) {
        Ok(h) => h,
        Err(msg) => {
            eprintln!("error: {msg}");
            return Ok(1);
        }
    };

    let (db, pubsub, relay_keypair) = connect_member_services().await?;

    let tenant = resolve_admin_tenant(&db).await?;
    use buzz_db::relay_members::RemoveResult;
    let result = if let Some(ref role) = role_filter {
        db.remove_relay_member_if_role(
            Scope::Home(tenant.community()),
            &pubkey_hex,
            role,
            &relay_keypair,
        )
        .await
    } else {
        db.remove_relay_member(Scope::Home(tenant.community()), &pubkey_hex, &relay_keypair)
            .await
    };

    match result.map(|write| (write.outcome, write.snapshot)) {
        Ok((RemoveResult::Removed, snapshot)) => {
            println!("removed {pubkey_hex}");
            fan_out_membership_list(&pubsub, &tenant, snapshot).await;
            let published = publish_member_disconnects(&db, &pubsub, &tenant, &pubkey_hex).await;
            Ok(removed_exit_code(published))
        }
        Ok((RemoveResult::NotFound, _)) => {
            // Rerunning after a removal whose disconnect was not confirmed
            // lands here, so the disconnect is retried before reporting.
            publish_member_disconnects(&db, &pubsub, &tenant, &pubkey_hex).await;
            eprintln!("error: member not found: {pubkey_hex}");
            Ok(2)
        }
        Ok((RemoveResult::IsOwner, _)) => {
            eprintln!(
                "error: cannot remove relay owner: {pubkey_hex}\n\
                 To change the owner, update RELAY_OWNER_PUBKEY and restart."
            );
            Ok(3)
        }
        Ok((RemoveResult::RoleMismatch, _)) => {
            let role_str = role_filter.as_deref().unwrap_or("(unknown)");
            eprintln!("error: role mismatch — {pubkey_hex} is not currently '{role_str}'");
            Ok(4)
        }
        Err(e) => {
            eprintln!("error: DB write failed: {e}");
            Ok(5)
        }
    }
}

/// Exit code after a committed removal: 0 once every disconnect was
/// published, 6 when it must be retried by rerunning the same command.
fn removed_exit_code(disconnect_published: bool) -> i32 {
    if disconnect_published {
        0
    } else {
        6
    }
}

/// Publish, to every relay server, a disconnect for `pubkey_hex` and every
/// agent recorded as its own. Idempotent, so a rerun retries it. Returns
/// whether each disconnect reached at least one subscribed relay server; that
/// is publication, not observed socket closure.
async fn publish_member_disconnects(
    db: &Db,
    pubsub: &PubSubManager,
    tenant: &TenantContext,
    pubkey_hex: &str,
) -> bool {
    let Ok(pubkey) = hex::decode(pubkey_hex) else {
        return false;
    };
    let agents = match db
        .list_agents_for_owner(Scope::Home(tenant.community()), &pubkey)
        .await
    {
        Ok(agents) => agents,
        Err(e) => {
            eprintln!(
                "warning: owned-agent lookup failed: {e}; disconnect not published, rerun to retry"
            );
            return false;
        }
    };
    let mut published = true;
    for key in std::iter::once(pubkey).chain(agents) {
        let command = buzz_pubsub::conn_control::ConnControl::DisconnectPubkey {
            pubkey: key,
            event_id: String::new(),
            reason: "blocked: access revoked".to_string(),
            unowned_only: false,
        };
        published &= matches!(pubsub.publish_conn_control(tenant, &command).await, Ok(n) if n > 0);
    }
    if published {
        println!("disconnect published");
    } else {
        eprintln!("warning: disconnect not confirmed by any relay server; rerun to retry");
    }
    published
}

async fn cmd_republish_members() -> Result<i32> {
    let (db, pubsub, relay_keypair) = connect_member_services().await?;
    let tenant = resolve_admin_tenant(&db).await?;
    let write = match db
        .rewrite_nip43_membership_list(Scope::Home(tenant.community()), &relay_keypair)
        .await
    {
        Ok(write) => write,
        Err(e) => {
            eprintln!("error: DB write failed: {e}");
            return Ok(5);
        }
    };
    if let Some(stored) = &write.snapshot {
        println!("republished membership list {}", stored.event.id.to_hex());
    }
    fan_out_membership_list(&pubsub, &tenant, write.snapshot).await;
    Ok(0)
}

async fn cmd_warm_activity() -> Result<i32> {
    let db = connect_db().await?;
    let tenant = resolve_admin_tenant(&db).await?;
    let warmed = db.warm_activity(tenant.community()).await?;
    println!(
        "rebuilt {} conversation rows and {} thread rows",
        warmed.channels, warmed.threads
    );
    if warmed.skipped > 0 {
        eprintln!(
            "error: {} rows were not rebuilt; run the command again",
            warmed.skipped
        );
        return Ok(4);
    }
    Ok(0)
}

async fn cmd_list_product_feedback(limit: u16) -> Result<i32> {
    let db = connect_db().await?;
    let feedback = db
        .list_product_feedback(Scope::Fleet, i64::from(limit))
        .await?;
    println!("{}", serde_json::to_string_pretty(&feedback)?);
    Ok(0)
}

async fn cmd_list_members() -> Result<i32> {
    let db = connect_db().await?;
    let tenant = resolve_admin_tenant(&db).await?;
    let members = db
        .list_relay_members(Scope::Home(tenant.community()))
        .await?;

    if members.is_empty() {
        println!("(no relay members)");
        return Ok(0);
    }

    println!(
        "{:<66} {:<8} {:<66} created_at",
        "pubkey", "role", "added_by"
    );
    println!("{}", "-".repeat(160));
    for m in &members {
        let added_by = m.added_by.as_deref().unwrap_or("-");
        println!(
            "{:<66} {:<8} {:<66} {}",
            m.pubkey,
            m.role,
            added_by,
            m.created_at.format("%Y-%m-%dT%H:%M:%SZ")
        );
    }

    Ok(0)
}

/// Validate that `role` is `"member"` or `"admin"`. Rejects `"owner"`.
fn validate_role(role: &str) -> std::result::Result<(), String> {
    match role {
        "member" | "admin" => Ok(()),
        "owner" => {
            Err("role 'owner' cannot be set via CLI — use RELAY_OWNER_PUBKEY config".to_string())
        }
        other => Err(format!(
            "invalid role '{other}': must be 'member' or 'admin'"
        )),
    }
}

/// Parse a bech32 npub or 64-char hex pubkey into lowercase hex.
fn parse_pubkey_hex(input: &str) -> std::result::Result<String, String> {
    nostr::PublicKey::parse(input)
        .map(|pk| pk.to_hex())
        .map_err(|e| format!("invalid pubkey '{input}': {e}"))
}

/// Push the kind:13534 list a membership change committed to Redis, so live
/// clients receive the updated roster. The list is already stored, so a
/// failed push only delays live updates.
async fn fan_out_membership_list(
    pubsub: &Arc<PubSubManager>,
    tenant: &TenantContext,
    snapshot: Option<buzz_core::StoredEvent>,
) {
    let Some(stored) = snapshot else {
        return;
    };
    // Community-global scope (EventTopic::Global) matches the relay's own
    // membership-list delivery; the tenant fixes the community.
    if let Err(e) = pubsub
        .publish_event(tenant, EventTopic::Global, &stored.event)
        .await
    {
        warn!("Redis publish of kind:13534 failed: {e}");
    }
}

/// Connect to DB, Redis pub/sub, and load the relay keypair.
///
/// `BUZZ_RELAY_PRIVATE_KEY` is required — the CLI signs kind:13534 events.
async fn connect_member_services() -> Result<(Db, Arc<PubSubManager>, Keys)> {
    let db = connect_db().await?;

    let relay_keypair = {
        let hex = std::env::var("BUZZ_RELAY_PRIVATE_KEY").map_err(|_| {
            anyhow::anyhow!(
                "BUZZ_RELAY_PRIVATE_KEY is required for add-member/remove-member/republish-members.\n\
                 The relay must have a stable signing key to publish kind:13534 events."
            )
        })?;
        Keys::parse(&hex).map_err(|e| anyhow::anyhow!("invalid BUZZ_RELAY_PRIVATE_KEY: {e}"))?
    };

    let redis_url =
        std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".to_string());

    let redis_pool = buzz_pubsub::redis_connection(&redis_url)
        .map_err(|e| anyhow::anyhow!("Redis connection setup failed: {e}"))?;

    let pubsub = Arc::new(
        PubSubManager::new(&redis_url, redis_pool)
            .await
            .map_err(|e| anyhow::anyhow!("PubSub init failed: {e}"))?,
    );

    Ok((db, pubsub, relay_keypair))
}

async fn connect_db() -> Result<Db> {
    Ok(Db::new(&db_config_from_env()).await?)
}

fn db_config_from_env() -> DbConfig {
    let db_url = std::env::var("DATABASE_URL").unwrap_or_else(|_| DbConfig::default().database_url);
    DbConfig {
        database_url: db_url,
        ..DbConfig::default()
    }
    .with_session_timeouts_from_env()
}

/// Resolve the deployment's tenant from the configured `RELAY_URL` host.
///
/// `buzz-admin` runs inside the relay container (`compose exec relay
/// buzz-admin …`), so it shares the relay's `RELAY_URL` and resolves the same
/// single community against the durable `communities` host map. This is
/// deliberately NOT a default tenant: an unmapped host fails closed with an
/// error, mirroring the relay's own `bind_community` row-zero seam. The CLI is
/// single-community per invocation — there is no cross-community sweep.
async fn resolve_admin_tenant(db: &Db) -> Result<TenantContext> {
    let relay_url =
        std::env::var("RELAY_URL").unwrap_or_else(|_| "ws://localhost:3000".to_string());
    // Derive the authority the *same* way startup seeding and live request
    // resolution do (`buzz_core::tenant::relay_url_authority`): host plus an
    // explicit non-default port, IPv6 brackets preserved. A plain
    // `Url::host_str()` drops the port/brackets, so for `ws://localhost:3000`
    // the admin would look up `localhost` while startup seeded `localhost:3000`
    // — and `wss://relay.example:8443` would resolve `relay.example`. Sharing
    // the helper keeps buzz-admin byte-identical to the community startup seeds.
    let host = relay_url_authority(&relay_url);
    let record = db
        .lookup_community_by_host(Scope::Fleet, &host)
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "RELAY_URL host '{host}' is not mapped to a community.\n\
             buzz-admin operates on the configured relay's community; ensure the \
             relay has started and seeded its community (or set RELAY_URL to a \
             mapped host)."
            )
        })?;
    Ok(TenantContext::resolved(record.id, record.host))
}

/// Exit code 0 when every group is in line, 1 when some rewrite failed.
async fn reconcile_mentionable_groups(
    mentionable_groups: bool,
    relay_key_arg: Option<String>,
) -> Result<i32> {
    let key_hex = relay_key_arg
        .or_else(|| std::env::var("BUZZ_RELAY_PRIVATE_KEY").ok())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "reconcile-mentionable-groups requires --relay-key or BUZZ_RELAY_PRIVATE_KEY"
            )
        })?;
    let relay_keys =
        Keys::parse(&key_hex).map_err(|e| anyhow::anyhow!("invalid relay key: {e}"))?;
    let db = connect_db().await?;
    let summary = mentionable_groups::run(&db, &relay_keys, mentionable_groups).await?;
    println!(
        "kind:39000 rewritten for {} group(s); {} failed",
        summary.repaired, summary.failed
    );
    Ok(i32::from(summary.failed > 0))
}

async fn reconcile_channels(
    channel_arg: Option<String>,
    relay_key_arg: Option<String>,
) -> Result<()> {
    use buzz_core::kind::KIND_NIP29_GROUP_ADMINS;
    use buzz_db::event::EventQuery;

    // Reads of group state that name no author return only rows the active
    // relay key signed, so every event this command writes must use it.
    let key_hex = relay_key_arg
        .or_else(|| std::env::var("BUZZ_RELAY_PRIVATE_KEY").ok())
        .ok_or_else(|| {
            anyhow::anyhow!("reconcile-channels requires --relay-key or BUZZ_RELAY_PRIVATE_KEY")
        })?;
    let relay_keys =
        Keys::parse(&key_hex).map_err(|e| anyhow::anyhow!("invalid relay key: {e}"))?;

    let db = connect_db().await?;
    let tenant = resolve_admin_tenant(&db).await?;
    let target_channel = channel_arg
        .as_deref()
        .map(uuid::Uuid::parse_str)
        .transpose()
        .map_err(|e| anyhow::anyhow!("invalid --channel UUID: {e}"))?;
    let channels = if let Some(target) = target_channel {
        vec![db
            .get_channel(Scope::Channel(tenant.community(), target))
            .await
            .map_err(|_| {
                anyhow::anyhow!("channel {target} not found in community {}", tenant.host())
            })?]
    } else {
        db.list_channels(Scope::Home(tenant.community()), None)
            .await?
    };
    if channels.is_empty() {
        println!("No channels in database.");
        return Ok(());
    }

    let mut reconciled = 0u32;
    let mut skipped = 0u32;

    for channel in &channels {
        let channel_id_str = channel.id.to_string();

        // Check if kind:39000 already exists
        let existing = db
            .query_events(
                Scope::Community(tenant.community()),
                &EventQuery {
                    kinds: Some(vec![39000]),
                    d_tag: Some(channel_id_str.clone()),
                    limit: Some(1),
                    ..EventQuery::for_community(tenant.community())
                },
            )
            .await
            .unwrap_or_default();

        if !existing.is_empty() && target_channel.is_none() {
            skipped += 1;
            continue;
        }

        let members = db
            .get_members(Scope::Channel(tenant.community(), channel.id))
            .await?;

        // A targeted repair is deliberately roster-only. kind:39000 metadata
        // is richer than this legacy backfill builder, and kind:39001 is not
        // part of the stale-roster incident; replacing either can destroy
        // canonical state. Full backfill still creates all three event kinds
        // for channels with no discovery metadata.
        if target_channel.is_none() {
            // kind:39000 — channel metadata
            {
                // This backfill cannot read the relay's mentionable-groups
                // switch, so it never advertises a group as mentionable; the
                // relay adds the flag back on the group's next edit or
                // re-emission.
                let channel = channel.clone().publishing_mentionable(false);
                let tags = buzz_db::channel::group_metadata_tags(&channel, &members)
                    .into_iter()
                    .map(Tag::parse)
                    .collect::<Result<Vec<_>, _>>()?;
                let event = EventBuilder::new(Kind::Custom(39000), "")
                    .tags(tags)
                    .sign_with_keys(&relay_keys)
                    .map_err(|e| anyhow::anyhow!("sign kind:39000: {e}"))?;
                db.replace_addressable_event(
                    Scope::Channel(tenant.community(), channel.id),
                    &event,
                )
                .await?;
            }

            // kind:39001 — admins
            {
                let tags = buzz_db::channel::group_admins_tags(
                    &channel_id_str,
                    &channel.identity(),
                    &members,
                )?;
                let event = EventBuilder::new(Kind::Custom(KIND_NIP29_GROUP_ADMINS as u16), "")
                    .tags(tags)
                    .sign_with_keys(&relay_keys)
                    .map_err(|e| anyhow::anyhow!("sign kind:39001: {e}"))?;
                db.replace_addressable_event(
                    Scope::Channel(tenant.community(), channel.id),
                    &event,
                )
                .await?;
            }
        }

        // kind:39002 — members
        {
            let tags = buzz_db::channel::group_members_tags(
                &channel_id_str,
                Some(&channel.identity()),
                &members,
            )?;
            let event = EventBuilder::new(Kind::Custom(39002), "")
                .tags(tags)
                .sign_with_keys(&relay_keys)
                .map_err(|e| anyhow::anyhow!("sign kind:39002: {e}"))?;
            db.replace_addressable_event(Scope::Channel(tenant.community(), channel.id), &event)
                .await?;
        }

        reconciled += 1;
    }

    println!(
        "Reconciled {reconciled} channels ({skipped} already had events, {} total).",
        channels.len()
    );
    Ok(())
}

#[cfg(test)]
mod storage_snapshot_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn storage_snapshot_holds_a_single_database_session() {
        let config = storage_snapshot_db_config(DbConfig {
            max_connections: 20,
            lock_timeout_ms: 123,
            ..DbConfig::default()
        });
        assert_eq!(config.max_connections, 1);
        assert_eq!(config.lock_timeout_ms, 123);
    }

    #[tokio::test]
    async fn failed_fold_never_invokes_snapshot_persistence() {
        let persist_calls = Arc::new(AtomicUsize::new(0));
        let observed_calls = Arc::clone(&persist_calls);
        let result = persist_completed_fold(
            async { Err::<BucketSnapshot, _>(SweepError::MalformedPage) },
            move |_, _| async move {
                observed_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await;

        assert!(result.is_err());
        assert_eq!(persist_calls.load(Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The default subscriber writes the deletion executor's warnings, such
    /// as a request blocked at claim, and the purge's per-batch progress as
    /// JSON records with their fields. It drops other buzz_db info and other
    /// crates' warnings. RUST_LOG replaces the default.
    #[test]
    fn log_subscriber_writes_deletion_warnings_as_json() {
        let emit = |rust_log: Option<&str>| -> Vec<serde_json::Value> {
            let logs = CapturedLogs::default();
            tracing::subscriber::with_default(log_subscriber(rust_log, logs.clone()), || {
                tracing::warn!(
                    target: "buzz_db::store::deletion",
                    request_id = "request-1",
                    blocked_reason = "catalog drift",
                    "community deletion request blocked at claim"
                );
                tracing::info!(
                    target: "buzz_db::store::deletion",
                    rows = 5000,
                    elapsed_ms = 12,
                    "community deletion purge batch committed"
                );
                tracing::info!(target: "buzz_db::pool", "below the default level");
                tracing::warn!(target: "sqlx::query", "another crate's warning");
            });
            logs.records()
        };

        let logged = emit(None);
        assert_eq!(logged.len(), 2, "{logged:?}");
        assert_eq!(logged[0]["level"], "WARN");
        assert_eq!(logged[0]["target"], "buzz_db::store::deletion");
        assert_eq!(logged[0]["fields"]["request_id"], "request-1");
        assert_eq!(logged[0]["fields"]["blocked_reason"], "catalog drift");
        assert_eq!(logged[1]["level"], "INFO");
        assert_eq!(logged[1]["fields"]["elapsed_ms"], 12);
        assert!(emit(Some("off")).is_empty());
        assert_eq!(emit(Some("info")).len(), 4);
    }

    /// Log output captured from a test subscriber.
    #[derive(Clone, Default)]
    struct CapturedLogs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLogs {
        /// Each captured line, parsed as a JSON log record.
        fn records(&self) -> Vec<serde_json::Value> {
            String::from_utf8_lossy(&self.0.lock().expect("log buffer"))
                .lines()
                .map(|line| serde_json::from_str(line).expect("JSON log line"))
                .collect()
        }
    }

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log buffer").extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// A committed removal whose disconnect was not published exits nonzero
    /// so the operator reruns it; a published one exits 0.
    #[test]
    fn unpublished_disconnect_after_removal_asks_for_a_rerun() {
        assert_eq!(removed_exit_code(false), 6);
        assert_eq!(removed_exit_code(true), 0);
    }

    #[test]
    fn parses_audit_verify() {
        let cli = Cli::try_parse_from(["buzz-admin", "audit-verify"]).expect("parse audit-verify");
        assert!(matches!(cli.command, Command::AuditVerify));
    }

    #[test]
    fn parses_partition_audit_month_horizon() {
        let cli = Cli::try_parse_from(["buzz-admin", "partition-audit", "--months-ahead", "6"])
            .expect("parse partition-audit command");
        assert!(matches!(
            cli.command,
            Command::PartitionAudit { months_ahead: 6 }
        ));
    }

    const OWNER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn communities_command_parses_archive() {
        let cli = Cli::try_parse_from([
            "buzz-admin",
            "communities",
            "archive",
            "--host",
            "example.communities.buzz.xyz",
            "--owner-pubkey",
            OWNER,
            "--operator-id",
            "codex",
            "--reason",
            "requested deletion",
        ])
        .unwrap();

        match cli.command {
            Command::Communities {
                command:
                    communities::CommunitiesCommand::Archive {
                        host,
                        owner_pubkey,
                        operator_id,
                        reason,
                    },
            } => {
                assert_eq!(host, "example.communities.buzz.xyz");
                assert_eq!(owner_pubkey, OWNER);
                assert_eq!(operator_id, "codex");
                assert_eq!(reason, "requested deletion");
            }
            _ => panic!("expected communities archive command"),
        }
    }

    #[test]
    fn communities_command_parses_unarchive() {
        let cli = Cli::try_parse_from([
            "buzz-admin",
            "communities",
            "unarchive",
            "--host",
            "example.communities.buzz.xyz",
            "--owner-pubkey",
            OWNER,
            "--operator-id",
            "codex",
            "--reason",
            "rollback",
        ])
        .unwrap();

        match cli.command {
            Command::Communities {
                command:
                    communities::CommunitiesCommand::Unarchive {
                        host,
                        owner_pubkey,
                        operator_id,
                        reason,
                    },
            } => {
                assert_eq!(host, "example.communities.buzz.xyz");
                assert_eq!(owner_pubkey, OWNER);
                assert_eq!(operator_id, "codex");
                assert_eq!(reason, "rollback");
            }
            _ => panic!("expected communities unarchive command"),
        }
    }

    #[test]
    fn communities_commands_require_all_safety_and_audit_arguments() {
        let missing_argument_cases = [
            vec![
                "buzz-admin",
                "communities",
                "archive",
                "--owner-pubkey",
                OWNER,
                "--operator-id",
                "codex",
                "--reason",
                "requested deletion",
            ],
            vec![
                "buzz-admin",
                "communities",
                "archive",
                "--host",
                "example.communities.buzz.xyz",
                "--operator-id",
                "codex",
                "--reason",
                "requested deletion",
            ],
            vec![
                "buzz-admin",
                "communities",
                "unarchive",
                "--host",
                "example.communities.buzz.xyz",
                "--owner-pubkey",
                OWNER,
                "--reason",
                "rollback",
            ],
            vec![
                "buzz-admin",
                "communities",
                "unarchive",
                "--host",
                "example.communities.buzz.xyz",
                "--owner-pubkey",
                OWNER,
                "--operator-id",
                "codex",
            ],
        ];

        for args in missing_argument_cases {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn communities_commands_do_not_expose_deletion_approval_arguments() {
        let command = Cli::try_parse_from([
            "buzz-admin",
            "communities",
            "archive",
            "--host",
            "example.communities.buzz.xyz",
            "--owner-pubkey",
            OWNER,
            "--operator-id",
            "codex",
            "--reason",
            "requested deletion",
            "--approved-by",
            "second-operator",
        ]);

        assert!(command.is_err());
    }

    #[test]
    fn partition_audit_outcomes_keep_their_json_names_and_exit_codes() {
        for (outcome, name, code) in [
            (PartitionAuditOutcome::Ok, "ok", 0),
            (PartitionAuditOutcome::Degraded, "degraded", 0),
            (PartitionAuditOutcome::Unsafe, "unsafe", 2),
            (PartitionAuditOutcome::Error, "error", 5),
        ] {
            assert_eq!(serde_json::to_value(outcome).unwrap(), name);
            assert_eq!(partition_audit_exit_code(outcome), code, "{name}");
        }
    }
}
