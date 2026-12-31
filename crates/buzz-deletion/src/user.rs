//! User inventory, account cleanup and persisted deletion workflows.

use anyhow::{bail, Result};
use buzz_db::user_deletion::ExecutionMode;
use clap::Subcommand;
use uuid::Uuid;

/// Inspect user data, run account cleanup or execute persisted workflows.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Fail immediately if this user's media uploads have not drained.
    WaitForDraining(wait_for_draining::Args),
    /// Inspect or delete one human's community content.
    ContentBatches(content_batches::Args),
    /// Run media cleanup directly, without a workflow request.
    MediaBatches(media::Args),
    /// Preview or delete profiles in one community.
    ProfileBatches(profile_batches::Args),
    /// Print account-table batches for one community or apply them with --delete.
    AccountBatches(account_batches::Args),
    /// Capture frozen human/agent inputs across stored communities, read-only.
    AccountScope {
        /// Human public key, hex or npub.
        #[arg(long, value_parser = content_batches::parse_pubkey)]
        pubkey: String,
    },
    /// Print affected communities as JSON; does not save or execute a request.
    Inventory {
        /// Human public key, as hex or npub.
        #[arg(long, value_parser = content_batches::parse_pubkey)]
        pubkey: String,
    },
    /// Create a new request ID and capture the current community inventory.
    Submit {
        /// Compatibility with independently submitted previews.
        #[arg(long, hide = true, requires = "pubkey")]
        read_only: bool,
        /// Human public key, as hex or npub.
        #[arg(long, value_parser = content_batches::parse_pubkey)]
        pubkey: String,
        /// Skip blocking and deleting the external account. Buzz data cleanup still runs.
        #[arg(long, conflicts_with = "read_only")]
        skip_account: bool,
        /// Submitting operator identity.
        #[arg(long)]
        requested_by: String,
        /// Optional explanation.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Approve the saved inventory; execution initializes the first stage.
    Approve {
        /// Request UUID returned by submit.
        id: Uuid,
        /// Approving operator identity (self-asserted).
        #[arg(long)]
        approved_by: String,
        /// Inventory digest from inspect; approval must match this exact inventory.
        #[arg(long)]
        inventory_digest: String,
    },
    /// Run a read-only preview or an approved deletion.
    Run {
        /// Original request UUID, or the preview UUID to resume a read-only run.
        id: Uuid,
        /// Block the login and execute the approved deletion.
        #[arg(long)]
        delete: bool,
        /// Confirm Buzz cleanup was verified and any provider retry can only affect the original account.
        #[arg(long, requires = "delete")]
        cleanup_verified: bool,
        /// Copy the original inventory to a fresh preview and return its ID in the result JSON. Pass a preview ID to resume it.
        #[arg(long, conflicts_with = "delete")]
        read_only: bool,
        /// Write selected row keys and media identifiers as JSON lines. Resume appends to the same request and mode.
        #[arg(long, value_name = "PATH")]
        write_row_ids: Option<std::path::PathBuf>,
        /// Trusted relay public key. Overrides the saved signer and configured relay identity.
        #[arg(long, value_parser=content_batches::parse_pubkey)]
        relay_pubkey: Option<String>,
        /// Maximum explicit row operations per batch.
        #[arg(long, default_value_t=100, value_parser=clap::value_parser!(u16).range(1..=100))]
        batch_size: u16,
        /// Maximum row operations in one handler invocation.
        #[arg(long, default_value_t=100_000, value_parser=clap::value_parser!(u32).range(1..=1_000_000))]
        max_items: u32,
        /// Worker identity; defaults to hostname and process id.
        #[arg(long)]
        executor_id: Option<String>,
        /// Execute one handler, transition to the next stage, and release ownership.
        #[arg(long)]
        next_step: bool,
    },
    /// List saved requests, newest first.
    List {
        /// Maximum number of rows.
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=1000))]
        limit: u16,
    },
    /// Show a saved request by UUID.
    Inspect {
        /// Original or preview request UUID.
        id: Uuid,
    },
}

/// Run the selected user-deletion command against PostgreSQL.
pub async fn run(command: Command) -> Result<i32> {
    let command = match command {
        Command::WaitForDraining(args) => return wait_for_draining::run(args).await,
        Command::ContentBatches(args) => return content_batches::run_command(args).await,
        Command::MediaBatches(args) => return media::run(args).await,
        Command::ProfileBatches(args) => return profile_batches::run(args).await,
        command => command,
    };
    if let Command::AccountBatches(args) = command {
        let mode = if args.delete {
            ExecutionMode::Delete
        } else {
            ExecutionMode::ReadOnly
        };
        // Command setup stays outside the handler. Neither mode runs startup
        // migrations or connects to Redis; preview defaults to read-only SQL.
        let db = buzz_db::Db::connect_cold_start(
            buzz_db::DbConfig {
                database_url: crate::required_env("DATABASE_URL")?,
                max_connections: 1,
                min_connections: 0,
                default_transaction_read_only: mode == ExecutionMode::ReadOnly,
                ..buzz_db::DbConfig::default()
            },
            "user_account_batches",
        )
        .await?;
        let summary = account_batches::run_command(&db, args, mode).await?;
        return Ok(if summary.supported_scope_exhausted {
            0
        } else {
            2
        });
    }
    let db = if matches!(
        command,
        Command::Inventory { .. } | Command::AccountScope { .. }
    ) {
        buzz_db::Db::connect_cold_start(
            buzz_db::DbConfig {
                database_url: crate::required_env("DATABASE_URL")?,
                max_connections: 1,
                min_connections: 0,
                default_transaction_read_only: true,
                ..buzz_db::DbConfig::default()
            },
            "user_inventory",
        )
        .await?
    } else {
        crate::connect_database().await?
    };
    let _backup_lock = match command {
        Command::Run { delete: true, .. } => Some(crate::hold_backup_lock(&db).await?),
        _ => None,
    };
    let store = db.entity_deletion_store();
    match command {
        Command::WaitForDraining(_)
        | Command::ContentBatches(_)
        | Command::MediaBatches(_)
        | Command::ProfileBatches(_) => {
            bail!("direct cleanup command dispatched above")
        }
        Command::AccountBatches(_) => anyhow::bail!("account command dispatched above"),
        Command::AccountScope { pubkey } => {
            crate::print_json(
                &db.user_deletion_store()
                    .generate_account_scope(&pubkey)
                    .await?,
            )?;
        }
        Command::Inventory { pubkey } => {
            crate::print_json(&db.user_deletion_store().generate_inventory(&pubkey).await?)?;
        }
        Command::Submit {
            read_only,
            pubkey,
            skip_account,
            requested_by,
            reason,
        } => {
            crate::print_json(
                &db.user_deletion_store()
                    .submit_with_account_option(
                        &pubkey,
                        &requested_by,
                        reason.as_deref(),
                        read_only,
                        skip_account,
                    )
                    .await?,
            )?;
        }
        Command::Approve {
            id,
            approved_by,
            inventory_digest,
        } => {
            db.user_deletion_store()
                .approve(id, &approved_by, &inventory_digest)
                .await?;
            crate::print_json(&store.inspect(id).await?)?;
        }
        Command::Run {
            id,
            delete,
            cleanup_verified,
            read_only,
            write_row_ids,
            relay_pubkey,
            batch_size,
            max_items,
            executor_id,
            next_step,
        } => {
            anyhow::ensure!(
                delete || read_only,
                "workflow execution requires --delete or --read-only"
            );
            let request = store.get(id).await?;
            // Earlier submissions may already identify the signer of historical records.
            let saved_signer = request
                .inventory_manifest
                .as_ref()
                .and_then(|manifest| manifest.get("discovery_relay_pubkey"))
                .and_then(|key| key.as_str());
            let relay_pubkey = match relay_pubkey.or_else(|| saved_signer.map(str::to_owned)) {
                Some(key) => Some(key),
                None => {
                    account_batches::configured_signer()?.map(|keys| keys.public_key().to_hex())
                }
            };
            let id = if read_only && !request.is_user_preview() {
                db.user_deletion_store().create_preview(id).await?.id
            } else {
                id
            };
            if cleanup_verified {
                let saved = store.inspect(id).await?;
                anyhow::ensure!(
                    saved
                        .stage_history
                        .iter()
                        .any(|row| row.stage == "delete_account"
                            && (row.is_current || row.status == "completed")),
                    "verify cleanup after the request reaches delete_account"
                );
            }
            let result = async {
                let code = worker::run(
                    &store,
                    id,
                    &executor_id.unwrap_or_else(crate::default_executor_id),
                    &worker::RunOptions {
                        db: db.clone(),
                        identity: if delete
                            && !buzz_db::user_deletion::UserDeletionInventory::read(&request)?
                                .skip_account
                        {
                            gate::IdentityGateConfig::from_env()?
                        } else {
                            None
                        },
                        cleanup_verified,
                        media: None,
                        row_ids: write_row_ids,
                        delete,
                        relay_pubkey,
                        batch_size,
                        max_items,
                        next_step,
                    },
                    &crate::shutdown_token(),
                )
                .await?;
                crate::print_json(&store.inspect(id).await?)?;
                Ok(code)
            }
            .await;
            return result.map_err(|error: anyhow::Error| {
                if read_only {
                    anyhow::anyhow!("preview request {id}: {error:#}")
                } else {
                    error
                }
            });
        }
        Command::List { limit } => crate::print_json(&store.list(limit).await?)?,
        Command::Inspect { id } => crate::print_json(&store.inspect(id).await?)?,
    }
    Ok(0)
}

mod account_batches;
mod content_batches;
mod delete_account;
mod gate;
mod handlers;
/// Direct upload-only media cleanup and its workflow handler.
pub mod media;
/// Standalone delegation of an owned community to community deletion.
pub mod owned_community;
mod profile_batches;
mod row_ids;
/// Read-only summaries of locally saved request progress and external waits.
pub mod summary;
mod transition;
mod worker;
mod workflow;

/// One-shot observation of outstanding user media uploads after admission is blocked.
pub mod wait_for_draining;
