//! The `channel_owner_grant` operator command: an approved grant of channel
//! ownership. With two signers this is the only way a relay operator makes
//! someone a channel owner; the direct `POST /channel-owners` is refused.

use axum::http::StatusCode;
use buzz_db::channel_owner_grant::{ChannelSelector, GrantRequest, OwnerGrant, OwnerGrantInput};
use buzz_db::operator_commands::CommandCompletion;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::state::AppState;

use super::{db_error, intent_pubkey, internal, refuse, Error};

/// The approver sees the channel by name and id; execution refuses the grant
/// if the channel no longer has that name.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    community_host: String,
    channel_id: Uuid,
    channel_name: String,
    pubkey: String,
    reason: Option<String>,
}

/// Whether `intent` has this kind's shape.
pub(super) fn valid_intent(intent: &Value) -> bool {
    serde_json::from_value::<Intent>(intent.clone()).is_ok() && intent_pubkey(intent).is_ok()
}

/// Grant the intent's receiver ownership inside the completion's
/// transaction, with the command id as the grant's request id and the
/// proposer as its actor, and hand the completion back with the receipt.
pub(super) async fn grant(
    state: &AppState,
    completion: Box<CommandCompletion>,
    intent: &Value,
) -> Result<(Box<CommandCompletion>, Value), Error> {
    let intent: Intent = serde_json::from_value(intent.clone()).map_err(|_| internal())?;
    let receiver = intent_pubkey(&json!({ "pubkey": intent.pubkey }))?;
    // Config-backed staff are not in the roster tables the store checks.
    if crate::api::admin::is_config_backed_pubkey(&state.config, &hex::encode(&receiver)) {
        let (status, code, message) = crate::api::admin::channel_owner::refusal_answer(
            buzz_db::channel_owner_grant::OwnerGrantRefusal::Staff,
        );
        return Err(refuse(status, code, message));
    }
    let host = buzz_core::tenant::normalize_host(&intent.community_host);
    let mut completion = completion;
    let community = completion
        .confirm_target_host(&host)
        .await
        .map_err(db_error)?
        .ok_or_else(|| {
            refuse(
                StatusCode::BAD_REQUEST,
                "unknown_community_host",
                "no community is served at this host",
            )
        })?;
    let command = completion.command.clone();
    let input = OwnerGrantInput {
        request: GrantRequest {
            community_id: community,
            request_id: command.id,
            actor_pubkey: &command.proposed_by,
            receiver: &receiver,
            reason: intent.reason.as_deref(),
            channel: ChannelSelector::Id(intent.channel_id),
        },
        channel_id: intent.channel_id,
    };
    let (completion, outcome) = state
        .db
        .grant_channel_owner_command(
            completion,
            buzz_db::Scope::Channel(community, intent.channel_id),
            &input,
            command.approved_by.as_deref(),
            &intent.channel_name,
        )
        .await
        .map_err(db_error)?;
    let receipt = match outcome {
        OwnerGrant::Granted(receipt) => receipt,
        OwnerGrant::RequestIdReused => {
            return Err(refuse(
                StatusCode::CONFLICT,
                "request_id_conflict",
                "this command id was already used by a direct grant",
            ))
        }
        OwnerGrant::Refused(refusal) => {
            let (status, code, message) = crate::api::admin::channel_owner::refusal_answer(refusal);
            return Err(refuse(status, code, message));
        }
        OwnerGrant::Replayed(_) => return Err(internal()),
    };
    Ok((
        completion,
        json!({
            "community_host": host,
            "channel_id": receipt.channel_id,
            "channel_name": intent.channel_name,
            "pubkey": hex::encode(&receiver),
            "action_id": receipt.action_id,
            "prior_role": receipt.prior_role,
        }),
    ))
}

#[cfg(test)]
#[path = "owner_grant_postgres_tests.rs"]
mod postgres_tests;
