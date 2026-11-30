//! Owned-community delegation. The caller owns claim, heartbeat and release.

use crate::community::prepare_submission;
use crate::RETRY_DELAY;
use anyhow::{bail, Context, Result};
use buzz_core::CommunityId;
use buzz_db::deletion::{DeletionRequest, DeletionRequestOrigin, DeletionStage, DeletionStore};
use buzz_db::entity_deletion::{EntityDeletionStore, EntityLease, EntityRequest, EntityStage};
use buzz_media::MediaStorage;
use serde_json::{json, Value};

/// Durable outcome of one observation; waiting is not successful completion.
#[derive(Debug, PartialEq, Eq)]
pub enum OwnedCommunityOutcome {
    /// The child still needs preparation, approval, execution, or intervention.
    Waiting,
    /// Logical community deletion finished; physical retention can remain.
    Completed,
}

/// Check the child first, submit only if missing, and save the result on this
/// user stage. Errors propagate after recording a retry when the lease is valid.
/// This never approves or runs the child, advances stages, or releases the lease.
pub async fn handle(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    row: &EntityStage,
    community_store: &DeletionStore,
    media: &MediaStorage,
) -> Result<OwnedCommunityOutcome> {
    if row.request_id != lease.request_id || row.stage != "delete_owned_community" {
        bail!("expected this request's delete_owned_community stage");
    }
    let row = store.start_stage(lease, row.id).await?;
    match observe(store, lease, &row, community_store, media).await {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            if let Err(save_error) = store
                .fail_stage(lease, row.id, &format!("{error:#}"), RETRY_DELAY)
                .await
            {
                return Err(error.context(format!("also could not save retry: {save_error}")));
            }
            Err(error)
        }
    }
}

async fn observe(
    store: &EntityDeletionStore,
    lease: &EntityLease,
    row: &EntityStage,
    community_store: &DeletionStore,
    media: &MediaStorage,
) -> Result<OwnedCommunityOutcome> {
    let request = store.get(lease.request_id).await?;
    let observation = resolve_child(&request, row, community_store, Some(media)).await?;
    let completed = observed_complete(&observation);
    if completed {
        store.save_stage_success(lease, row.id, observation).await?;
        Ok(OwnedCommunityOutcome::Completed)
    } else {
        store.save_stage_waiting(lease, row.id, observation).await?;
        Ok(OwnedCommunityOutcome::Waiting)
    }
}

pub(super) async fn run_stage(
    request: &EntityRequest,
    row: &EntityStage,
    communities: &DeletionStore,
    storage: &MediaStorage,
) -> Result<Value> {
    resolve_child(request, row, communities, Some(storage)).await
}

const DELETION_COMPLETE: &str = "logical_deletion_complete";

pub(super) fn observed_complete(result: &Value) -> bool {
    result["reason"] == DELETION_COMPLETE
}

pub(super) fn approved_community(
    request: &EntityRequest,
    row: &EntityStage,
) -> Result<CommunityId> {
    let community_id = row
        .target_community_id
        .context("missing owned community ID")?;
    let inputs = &row.metadata_json["inputs"];
    let inventory = request
        .inventory_manifest
        .as_ref()
        .context("missing inventory")?;
    let approved_community = inventory["communities"]
        .as_array()
        .context("missing inventory communities")?
        .iter()
        .find(|community| community["community_id"] == community_id.to_string())
        .context("owned community is outside approved inventory")?;
    if request.entity_type != "user"
        || row.stage != "delete_owned_community"
        || inputs["target"] != request.target
        || &inputs["community"] != approved_community
        || approved_community["relationship"] != "owner"
    {
        bail!("stage inputs do not match the approved owned-community inventory");
    }
    Ok(CommunityId::from_uuid(community_id))
}

async fn resolve_child(
    request: &EntityRequest,
    row: &EntityStage,
    community_store: &DeletionStore,
    media: Option<&MediaStorage>,
) -> Result<Value> {
    let community = approved_community(request, row)?;
    anyhow::ensure!(
        !request.target.starts_with("read-only:"),
        "read-only requests cannot submit community deletions"
    );
    let previous = row
        .metadata_json
        .get("waiting")
        .or_else(|| row.metadata_json.get("result"));
    let saved_id = previous.and_then(|value| value["child_request_id"].as_str());
    let state = community_store.community_state(community).await?;
    let mut status = json!({
        "kind":"community_deletion", "delegated":true, "community_id":community.as_uuid(),
        "community_host":row.metadata_json["inputs"]["community"]["label"], "community_state":state,
        "child_request_id":saved_id, "observed_at":chrono::Utc::now(),
    });
    match state.as_str() {
        "tombstone" => {
            status["reason"] = DELETION_COMPLETE.into();
            return Ok(status);
        }
        "quiescing" | "fenced" => {
            if let Some(child) = community_store.find_for_community(community).await? {
                let mut result = observation(&child);
                result["community_state"] = state.into();
                result["delegated"] = true.into();
                return Ok(result);
            }
            status["reason"] = "community_execution_pending".into();
            status["operator_action"] =
                "Wait for the community to be marked deleted, then resume.".into();
            return Ok(status);
        }
        "active" => {}
        _ => bail!("unknown deletion state {state} for community {community}"),
    }
    let child = match community_store.find_for_community(community).await? {
        Some(child) => {
            community_store
                .check_user_deletion_owner(community, &request.target)
                .await?;
            child
        }
        None if saved_id.is_some() || media.is_none() => {
            status["reason"] = "submitted_request_missing".into();
            status["operator_action"] =
                "Investigate the missing community request before resuming user deletion.".into();
            return Ok(status);
        }
        None => {
            let impact = &row.metadata_json["inputs"]["community"];
            let mut reason = format!("User deletion request {}; stage {}", request.id, row.id);
            if let Some(count) = impact["other_member_count"].as_u64() {
                reason.push_str(&format!(". At inventory: human owner {}, agent owner {}, other owners {}, other members {count}.",
                    impact["owned_by_human"] == true, impact["owned_by_agent"] == true, impact["other_owner_count"]));
            }
            let submission = community_store
                .submit_for_user_deletion(
                    community,
                    &request.target,
                    &request.requested_by,
                    &reason,
                )
                .await;
            prepare_submission(
                community_store,
                media.context("missing storage for submission")?,
                None,
                Some(community),
                submission,
            )
            .await?
        }
    };
    let mut result = observation(&child);
    result["delegated"] = true.into();
    Ok(result)
}

pub(super) async fn refresh(
    request: &EntityRequest,
    row: &EntityStage,
    communities: &DeletionStore,
) -> Result<(Value, bool)> {
    let result = resolve_child(request, row, communities, None).await?;
    let complete = observed_complete(&result);
    Ok((result, complete))
}

fn observation(child: &DeletionRequest) -> Value {
    let id = child.id.to_string();
    let inspect = json!(["buzz-admin", "deletions", "inspect", id]);
    let (reason, action, commands) = if child.stage == DeletionStage::Aborted {
        (
            "operator_intervention",
            "Inspect the aborted child. To continue deletion, submit a replacement for this community; the user stage will follow it on the next invocation.",
            vec![inspect, json!(["buzz-admin", "deletions", "submit", "--host", child.community_host, "--requested-by", "<operator>"])],
        )
    } else if child.blocked_reason.is_some() {
        (
            "operator_intervention",
            "Inspect and fix the recorded cause, then unblock the community deletion request.",
            vec![
                inspect,
                json!([
                    "buzz-admin",
                    "deletions",
                    "unblock",
                    id,
                    "--unblocked-by",
                    "<operator>",
                    "--reason",
                    "<remediation>"
                ]),
            ],
        )
    } else {
        match child.stage {
            DeletionStage::Submitted if child.request_origin == DeletionRequestOrigin::Owner => (
                "owner_preparation_pending",
                "Let the community deletion drain prepare and approve the existing owner-origin request after validating its recorded owner intent.",
                vec![inspect],
            ),
            DeletionStage::Submitted => (
                "preparation_required",
                "Finish community inventory preparation using the original submitter, then obtain separate community approval.",
                vec![inspect, json!(["buzz-admin", "deletions", "submit", "--host", child.community_host, "--requested-by", child.requested_by])],
            ),
            DeletionStage::Inventoried => (
                "approval_required",
                "Review the child's frozen inventory, then have an operator approve the community deletion separately.",
                vec![inspect, json!(["buzz-admin", "deletions", "approve", id, "--approved-by", "<operator>"])],
            ),
            _ => (
                "community_execution_pending",
                "Community deletion runs independently through its worker/drain or an operator run. Invoke this user-stage handler again after it progresses.",
                vec![inspect, json!(["buzz-admin", "deletions", "run", id])],
            ),
        }
    };
    json!({
        "kind": "community_deletion",
        "child_request_id": child.id,
        "community_id": child.community_id.as_uuid(),
        "community_host": child.community_host,
        "child_stage": child.stage,
        "child_updated_at": child.updated_at,
        "observed_at": chrono::Utc::now(),
        "inventory_digest": child.inventory_digest,
        "blocked_reason": child.blocked_reason,
        "last_error": child.last_error,
        "next_attempt_at": child.next_attempt_at,
        "completed_at": child.completed_at,
        "reason": reason,
        "operator_action": action,
        "commands": commands,
        "retention_pending": child.stage == DeletionStage::RetentionPending,
    })
}

#[cfg(test)]
mod postgres_tests;
