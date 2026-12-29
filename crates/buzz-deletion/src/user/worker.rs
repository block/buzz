//! Ownership and dispatch only; get_next_stage owns all workflow routing.

use std::time::Duration;

use anyhow::{bail, Result};
use buzz_db::entity_deletion::{EntityDeletionStore, EntityLease, EntityStage, NextStage};
use buzz_db::user_deletion::ExecutionMode;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::handlers::HandlerProgress;
use super::{handlers, transition::UserDeletionTransition};
use crate::{DEFAULT_LEASE_DURATION, HEARTBEAT_INTERVAL};

/// Execution controls for a user deletion or preview.
pub(super) struct RunOptions {
    pub db: buzz_db::Db,
    pub media: Option<std::sync::Arc<buzz_media::MediaStorage>>,
    pub delete: bool,
    pub identity: Option<super::gate::IdentityGateConfig>,
    pub cleanup_verified: bool,
    pub row_ids: Option<std::path::PathBuf>,
    pub relay_pubkey: Option<String>,
    pub batch_size: u16,
    pub max_items: u32,
    pub next_step: bool,
}

impl RunOptions {
    pub(super) fn mode(&self) -> ExecutionMode {
        if self.delete {
            ExecutionMode::Delete
        } else {
            ExecutionMode::ReadOnly
        }
    }
}

/// Resources opened only after validation and a successful claim.
pub(super) struct HandlerOptions<'a> {
    pub options: &'a RunOptions,
    pub report: Option<std::fs::File>,
}

impl std::ops::Deref for HandlerOptions<'_> {
    type Target = RunOptions;
    fn deref(&self) -> &RunOptions {
        self.options
    }
}

pub(super) async fn run(
    store: &EntityDeletionStore,
    id: Uuid,
    owner: &str,
    options: &RunOptions,
    shutdown: &CancellationToken,
) -> Result<i32> {
    // The command selects this workflow; shared storage accepts other entity types.
    let request = store.get(id).await?;
    if request.entity_type != "user" {
        bail!(
            "user-deletions run does not support entity type {}",
            request.entity_type
        );
    }
    buzz_db::user_deletion::UserDeletionInventory::read(&request)?;
    // Preserve opaque account identities in existing inventories. A mode-tagged
    // manifest from an unsupported workflow must never authorize deletion.
    anyhow::ensure!(
        request
            .inventory_manifest
            .as_ref()
            .is_none_or(|m| m.get("execution_mode").is_none()),
        "unsupported saved execution mode"
    );
    anyhow::ensure!(options.delete != request.is_user_preview(),
        "real workflow execution requires --delete for a deletion request or --read-only for a read-only request");
    if options.delete && matches!(request.status.as_str(), "completed" | "running") {
        store.resume_delegated_review(id).await?;
        if request.status == "completed" && store.get(id).await?.status == "completed" {
            return Ok(0);
        }
    }
    anyhow::ensure!(!options.delete || options.relay_pubkey.is_some(),
        "delete requires a trusted relay signer for hidden-DM preferences; configure BUZZ_RELAY_PRIVATE_KEY or supply --relay-pubkey");
    let Some(lease) = store
        .claim_for_mode(id, owner, DEFAULT_LEASE_DURATION, options.mode())
        .await?
    else {
        if store.get(id).await?.status == "completed" {
            return Ok(0);
        }
        bail!("request is unapproved, not yet due for retry, or leased by another worker");
    };
    let result = execute_claim(store, &lease, options, shutdown).await;
    // This generation-checked release is harmless after completion, a recorded
    // failure, or takeover. Never leave a background heartbeat running on return.
    let released = store.release(&lease).await;
    finish_claim(result, released)
}

fn finish_claim(result: Result<i32>, released: buzz_db::Result<bool>) -> Result<i32> {
    match (result, released) {
        (Err(error), Err(release_error)) => {
            // buzz-admin prints Display, so the outer message must include both.
            let message =
                format!("{error:#}; also failed to release deletion lease: {release_error}");
            Err(error.context(message))
        }
        (Err(error), Ok(_)) => Err(error),
        (Ok(_), Err(error)) => Err(error.into()),
        (Ok(code), Ok(_)) => Ok(code),
    }
}

async fn execute_claim(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    options: &RunOptions,
    shutdown: &CancellationToken,
) -> Result<i32> {
    let report = options
        .row_ids
        .as_deref()
        .map(|path| super::row_ids::open_report(path, lease.request_id, options.delete))
        .transpose()?;
    let options = &HandlerOptions { options, report };
    let transition = UserDeletionTransition::new(store);
    let mut previous_stage_id = None;
    let mut executed = 0;
    // Keep ordinary runs bounded; stepping uses the same transition boundary.
    let handler_budget = if options.next_step { 1 } else { 100 };
    loop {
        if shutdown.is_cancelled() {
            return Ok(130);
        }
        match transition.get_next_stage(lease, previous_stage_id).await? {
            NextStage::Finished => return Ok(0),
            NextStage::WaitUntil(deadline) => {
                eprintln!("request {} waits until {deadline}", lease.request_id);
                return Ok(1);
            }
            NextStage::Stage(row) => {
                if let Some(warning) = row.metadata_json.get("warning") {
                    super::delete_account::print_warning(warning);
                }
                if executed >= handler_budget {
                    if options.next_step {
                        return Ok(0);
                    }
                    eprintln!(
                        "Request {} has more stages. Run it again to continue.",
                        lease.request_id
                    );
                    return Ok(3);
                }
                match run_stage_with_heartbeat(
                    store,
                    lease,
                    &row,
                    options,
                    shutdown,
                    HEARTBEAT_INTERVAL,
                )
                .await?
                {
                    HandlerProgress::Advance => {}
                    HandlerProgress::Stop => return Ok(130),
                    HandlerProgress::Waiting => return Ok(3),
                }
                previous_stage_id = Some(row.id);
                executed += 1;
            }
        }
    }
}

async fn run_stage_with_heartbeat(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    stage: &EntityStage,
    options: &HandlerOptions<'_>,
    shutdown: &CancellationToken,
    heartbeat_period: Duration,
) -> Result<HandlerProgress> {
    let handler = handlers::dispatch(store, lease, stage, options);
    tokio::pin!(handler);
    let mut interval = tokio::time::interval(heartbeat_period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Poll renewal alongside the handler. Awaiting renewal inside a selected
    // timer branch would stop polling a handler that may hold the parent lock.
    // Both futures live here, so cancellation leaves no detached heartbeat task.
    // A handler can finish mid-heartbeat; `heartbeat` is one autocommit
    // statement so that drop cannot strand an open transaction on the pool.
    let renewal = async {
        loop {
            interval.tick().await;
            if let Err(error) = store.heartbeat(lease, DEFAULT_LEASE_DURATION).await {
                return error;
            }
        }
    };
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => Ok(HandlerProgress::Stop),
        result = &mut handler => result,
        error = renewal => Err(error.into()),
    }
}

#[cfg(test)]
#[path = "worker_postgres_tests.rs"]
mod postgres_tests;

#[cfg(test)]
#[path = "account_worker_postgres_tests.rs"]
mod account_postgres_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_failure_preserves_execution_error_and_reports_both() {
        let original = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "handler failed");
        let error = finish_claim(
            Err(original.into()),
            Err(buzz_db::DbError::InvalidData("release failed".into())),
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        let report = error.to_string();
        assert!(report.contains("handler failed"));
        assert!(report.contains("release failed"));
    }

    #[test]
    fn release_failure_after_success_is_not_swallowed() {
        assert!(finish_claim(
            Ok(0),
            Err(buzz_db::DbError::InvalidData("release failed".into()))
        )
        .is_err());
        assert_eq!(finish_claim(Ok(1), Ok(false)).unwrap(), 1);
    }
}
