//! Dispatch account cleanup handlers; transitions own routing.

use super::worker::HandlerOptions;
use crate::RETRY_DELAY;
use anyhow::{bail, ensure, Context, Result};
use buzz_db::entity_deletion::{EntityDeletionStore, EntityLease, EntityStage};
use buzz_db::user_deletion::{
    account_batches::{AccountBatchOptions, GlobalAccountBatchOptions},
    content_batches::ContentBatchOptions,
    profile_batches::ProfileBatchOptions,
    UserDeletionInventory,
};

pub(super) enum HandlerProgress {
    Advance,
    Stop,
    Waiting,
}

pub(super) async fn dispatch(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    row: &EntityStage,
    options: &HandlerOptions<'_>,
) -> Result<HandlerProgress> {
    // Identity handlers journal uncertainty before sending and own their retry state.
    if options.delete {
        match row.stage.as_str() {
            "gate_user" => {
                let request = store.get(lease.request_id).await?;
                super::gate::handle(store, lease, row, &request, options).await?;
                return Ok(HandlerProgress::Advance);
            }
            "delete_account" => {
                return super::delete_account::handle(store, lease, row, options).await
            }
            _ => {}
        }
    }
    let row = store.start_stage(lease, row.id).await?;
    let outcome = execute_and_save(store, lease, &row, options).await;
    if let Err(error) = outcome {
        let reason = format!("{error:#}");
        store
            .fail_stage(lease, row.id, &reason, RETRY_DELAY)
            .await
            .with_context(|| format!("{reason}; could not record stage failure"))?;
        return Err(error);
    }
    outcome
}

async fn execute_and_save(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    row: &EntityStage,
    options: &HandlerOptions<'_>,
) -> Result<HandlerProgress> {
    if let Some(community) = row.target_community_id {
        if row.stage != "delete_owned_community" || !options.delete {
            let state = store
                .community_state(buzz_core::CommunityId::from_uuid(community))
                .await?;
            match state.as_str() {
                "active" => {}
                "tombstone" => {
                    store
                        .save_stage_success(
                            lease,
                            row.id,
                            serde_json::json!({"community_state":"tombstone"}),
                        )
                        .await?;
                    return Ok(HandlerProgress::Advance);
                }
                "quiescing" | "fenced" => {
                    eprintln!("Waiting for community {community} ({state}) to be marked deleted.");
                    store
                        .save_stage_waiting(
                            lease,
                            row.id,
                            serde_json::json!({"community_state":state}),
                        )
                        .await?;
                    return Ok(HandlerProgress::Waiting);
                }
                _ => bail!("unknown deletion state {state} for community {community}"),
            }
        }
    }
    let mut result = execute(store, lease, row, options).await?;
    if row.stage == "wait_for_draining" && result["drained"] == false {
        eprintln!("Waiting for media uploads to finish. Rerun this request to check again.");
        store.save_stage_waiting(lease, row.id, result).await?;
        return Ok(HandlerProgress::Waiting);
    }
    if matches!(row.stage.as_str(), "wait_for_completion" | "global_cleanup") {
        let summary = super::summary::final_review(store, lease, row, options, &result).await?;
        let waiting = !summary.remaining.is_empty();
        for item in &summary.remaining {
            eprintln!(
                "Waiting for community {} (request {}). {}",
                item["community_id"], item["child_request_id"], item["operator_action"]
            );
        }
        result["summary"] = serde_json::to_value(summary)?;
        if waiting {
            store.save_stage_waiting(lease, row.id, result).await?;
            return Ok(HandlerProgress::Waiting);
        }
    }
    if row.stage == "delete_owned_community" && options.delete {
        let complete = super::owned_community::observed_complete(&result);
        store
            .save_owned_observation(lease, row.id, row.id, result, complete)
            .await?;
    } else {
        store.save_stage_success(lease, row.id, result).await?;
    }
    Ok(HandlerProgress::Advance)
}

async fn execute(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    row: &EntityStage,
    options: &HandlerOptions<'_>,
) -> Result<serde_json::Value> {
    let target = row.metadata_json["inputs"]["target"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing target input"))?;
    // Older preview targets contain just the subject after the prefix.
    let preview = target.strip_prefix("read-only:");
    let subject = preview
        .map(|value| value.splitn(3, '/').nth(2).unwrap_or(value))
        .unwrap_or(target);
    ensure!(
        options.delete == preview.is_none(),
        "execution mode differs from request"
    );
    if row.stage == "wait_for_draining" {
        return Ok(serde_json::to_value(
            super::wait_for_draining::observe(&options.db, subject).await?,
        )?);
    }
    if row.stage == "purge_media" {
        return purge_media(row, options, subject).await;
    }
    if row.stage == "purge_content" {
        return purge_content(store, lease, row, options, subject).await;
    }
    if row.stage == "purge_account" {
        let db = &options.db;

        let mode = options.mode();
        let community = row
            .target_community_id
            .context("missing account community")?;
        let summary = super::account_batches::store(db, mode)?
            .run_account_batches(
                &AccountBatchOptions {
                    community,
                    pubkey: subject.to_owned(),
                    batch_size: options.batch_size,
                    max_items: options.max_items,
                },
                mode,
                &mut options.batch_output(row),
                options.delete.then_some((lease, row.id)),
            )
            .await?;
        ensure!(
            summary.supported_scope_exhausted,
            "account batch limit reached; rerun to continue"
        );
        return Ok(serde_json::to_value(summary)?);
    }
    if row.stage == "purge_global" {
        return purge_global(store, lease, row, options, subject).await;
    }
    if matches!(
        row.stage.as_str(),
        "delete_owned_community"
            | "gate_user"
            | "delete_account"
            | "wait_for_completion"
            | "global_cleanup"
            | "purge_profile"
    ) {
        return handle_remaining_stage(store, lease, row, options, subject).await;
    }
    bail!("unknown user deletion stage {}", row.stage);
}

async fn purge_media(
    row: &EntityStage,
    options: &HandlerOptions<'_>,
    subject: &str,
) -> Result<serde_json::Value> {
    let db = &options.db;
    // Keep workflow stdout a single inspection JSON document.
    super::media::handle_with_storage(
        db,
        options.media.as_deref(),
        subject,
        options.delete,
        &mut std::io::stderr(),
        options.ids(row).as_ref(),
    )
    .await
}

async fn purge_content(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    row: &EntityStage,
    options: &HandlerOptions<'_>,
    subject: &str,
) -> Result<serde_json::Value> {
    let db = &options.db;
    let request = store.get(lease.request_id).await?;
    let inventory = UserDeletionInventory::read(&request)?;
    let community = row
        .target_community_id
        .context("missing content community")?;
    ensure!(
        row.request_id == request.id
            && row.metadata_json["inputs"] == inventory.inputs(&request.target, Some(community))?,
        "content stage differs from approved inventory"
    );
    let summary = db
        .user_deletion_store()
        .run_message_batches(
            &ContentBatchOptions {
                community,
                pubkey: subject.into(),
                relay_pubkey: options.relay_pubkey.clone(),
                batch_size: options.batch_size,
                max_items: options.max_items,
            },
            options.mode(),
            options.delete.then_some((lease, row.id)),
            &mut options.batch_output(row),
        )
        .await?;
    let mut result = serde_json::json!({"content": summary});
    if options.relay_pubkey.is_none() {
        result["excluded"] =
            "Relay-signed hidden-DM preferences (30622): missing trusted relay public key.".into();
    }
    Ok(result)
}

/// Remove the target's deployment-wide rows: database operator roles, listener
/// registrations and all submitted feedback. The approved request is the
/// authority; the relay's signing key is recorded as the role-revocation actor.
async fn purge_global(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    row: &EntityStage,
    options: &HandlerOptions<'_>,
    subject: &str,
) -> Result<serde_json::Value> {
    let request = store.get(lease.request_id).await?;
    let inventory = UserDeletionInventory::read(&request)?;
    ensure!(
        inventory.global_cleanup
            && row.target_community_id.is_none()
            && row.request_id == request.id
            && row.metadata_json["inputs"] == inventory.inputs(&request.target, None)?,
        "global cleanup stage differs from approved request"
    );
    let mode = options.mode();
    let mut warning = None;
    let mut actor = None;
    let mut preview_skip_communities = Vec::new();
    // Only this process's configuration is visible here, not every relay's.
    let configured = super::account_batches::configured_operator(subject);
    if options.delete {
        ensure!(!configured?, CONFIGURED_OPERATOR);
        actor = revocation_actor(
            super::account_batches::configured_signer()?,
            options.relay_pubkey.as_deref(),
        );
    } else {
        warning = configured_operator_warning(configured);
        if let Some(warning) = &warning {
            eprintln!("Warning: {warning}");
        }
        // A preview counts each feedback row once: skip communities whose
        // purge_account already counted theirs. An owned community's deletion
        // only awaits approval, so this stage still counts its rows.
        preview_skip_communities = store
            .inspect(request.id)
            .await?
            .stage_history
            .iter()
            .filter(|stage| stage.stage == "purge_account" && stage.status == "completed")
            .filter_map(|stage| stage.target_community_id)
            .collect();
    }
    let summary = super::account_batches::store(&options.db, mode)?
        .run_global_account_batches(
            &GlobalAccountBatchOptions {
                pubkey: subject.to_owned(),
                actor,
                batch_size: options.batch_size,
                max_items: options.max_items,
                preview_skip_communities,
            },
            mode,
            &mut options.batch_output(row),
            options.delete.then_some((lease, row.id)),
        )
        .await?;
    // Deletion commits each batch, so a rerun continues. A preview keeps no
    // cursor between runs, so only a higher limit gets it further.
    ensure!(
        summary.supported_scope_exhausted,
        if options.delete {
            "global batch limit reached; rerun to continue"
        } else {
            "global preview limit reached; a preview restarts from the first row, so rerun with a higher --max-items"
        }
    );
    let mut result = serde_json::to_value(summary)?;
    if let Some(warning) = warning {
        result["warning"] = warning.into();
    }
    Ok(result)
}

const CONFIGURED_OPERATOR: &str = "target is a config-backed operator; remove that authority from every relay configuration, then rerun";

/// Tell a preview's reader that deletion will refuse a configured operator.
/// A preview changes nothing, so it warns instead of failing.
fn configured_operator_warning(configured: Result<bool>) -> Option<String> {
    match configured {
        Ok(false) => None,
        Ok(true) => Some(format!(
            "deletion will stop at purge_global: {CONFIGURED_OPERATOR}"
        )),
        Err(error) => Some(format!(
            "deletion will stop at purge_global: could not read configured operators: {error:#}"
        )),
    }
}

/// The key recorded as revoking the target's role. A `--relay-pubkey` override
/// names whose events to treat as relay-signed; it must not choose the audit
/// actor when the relay's signing key is known.
fn revocation_actor(signer: Option<nostr::Keys>, relay_pubkey: Option<&str>) -> Option<String> {
    match signer {
        Some(keys) => Some(keys.public_key().to_hex()),
        None => relay_pubkey.map(str::to_owned),
    }
}

async fn handle_remaining_stage(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    row: &EntityStage,
    options: &HandlerOptions<'_>,
    subject: &str,
) -> Result<serde_json::Value> {
    match row.stage.as_str() {
        "gate_user" | "delete_account" if !options.delete => {
            Ok(serde_json::json!({"execution_mode":"read-only", "skipped":true}))
        }
        "wait_for_completion" => Ok(serde_json::json!({})),
        "global_cleanup" => {
            let mode = if options.delete {
                "delete"
            } else {
                "read-only"
            };
            Ok(serde_json::json!({"execution_mode":mode,"implemented":false}))
        }
        "delete_owned_community" => {
            let request = store.get(lease.request_id).await?;
            if !options.delete {
                let community = super::owned_community::approved_community(&request, row)?;
                let proposal = serde_json::json!({"community_id": community.as_uuid(), "action": "would_submit"});
                if let Some(ids) = options.ids(row) {
                    ids.record(proposal.clone())?;
                }
                return Ok(proposal);
            }
            let configured;
            let storage = match options.media.as_deref() {
                Some(storage) => storage,
                None => {
                    configured = super::media::configured_storage()?;
                    &configured
                }
            };
            let db = &options.db;
            let metadata = super::owned_community::run_stage(
                store,
                &request,
                row,
                &db.deletion_store(),
                storage,
            )
            .await?;
            if let Some(ids) = options.ids(row) {
                ids.record(serde_json::json!({"child_request_id":metadata["child_request_id"],"action":"delegate"}))?;
            }
            Ok(metadata)
        }
        "purge_profile" => {
            let db = &options.db;
            let profiles = db.user_deletion_store();
            let batch = ProfileBatchOptions {
                community: row
                    .target_community_id
                    .context("missing profile community")?,
                pubkey: subject.into(),
                relay_pubkeys: options.relay_pubkey.iter().cloned().collect(),
                batch_size: options.batch_size,
                max_items: options.max_items,
            };
            let mut output = options.batch_output(row);
            let summary = if options.delete {
                let secret = std::env::var("BUZZ_RELAY_PRIVATE_KEY").ok();
                profiles
                    .delete_profile_stage(&batch, secret.as_deref(), (lease, row.id), &mut output)
                    .await?
            } else {
                profiles.preview_profile_plan(&batch, &mut output).await?
            };
            Ok(serde_json::to_value(summary)?)
        }
        name => bail!("real handler {name} is not implemented for deletion"),
    }
}

#[cfg(test)]
mod tests {
    use super::{configured_operator_warning, revocation_actor};

    #[test]
    fn revocation_actor_prefers_the_relay_signing_key_over_the_override() {
        let signer = nostr::Keys::generate();
        let signer_hex = signer.public_key().to_hex();
        let other = nostr::Keys::generate().public_key().to_hex();
        assert_eq!(
            revocation_actor(Some(signer), Some(&other)),
            Some(signer_hex)
        );
        assert_eq!(revocation_actor(None, Some(&other)), Some(other));
        assert_eq!(revocation_actor(None, None), None);
    }

    #[test]
    fn preview_warns_when_deletion_would_refuse_a_configured_operator() {
        assert_eq!(configured_operator_warning(Ok(false)), None);
        let warning = configured_operator_warning(Ok(true)).unwrap();
        assert!(warning.contains("config-backed operator"), "{warning}");
        let warning = configured_operator_warning(Err(anyhow::anyhow!("bad key"))).unwrap();
        assert!(warning.contains("bad key"), "{warning}");
    }
}
