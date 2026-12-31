//! The `channel_rename` operator command: an approved rename of a listed
//! channel, archived ones included, without channel authority. With two
//! signers this is the only way a relay operator renames such a channel; the
//! kind:9002 operator exceptions are off then.

use std::sync::Arc;

use axum::{http::StatusCode, Json};
use buzz_db::operator_commands::CommandCompletion;
use nostr::{Event, PublicKey};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::state::AppState;

use super::refuse;

type Refusal = (StatusCode, Json<Value>);

const KIND_EDIT_METADATA: u16 = 9002;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    community_host: String,
    channel_id: Uuid,
    expected_name: String,
    new_name: String,
}

/// Rename the intent's channel by storing `event`, the completing signer's
/// signed kind:9002 that sets exactly the new name, inside the completion's
/// transaction, which it hands back with the receipt. The receipt names the
/// community host, channel, both names and the event.
pub(super) async fn rename(
    state: &AppState,
    completion: Box<CommandCompletion>,
    intent: &Value,
    event: Option<&Event>,
    signer: &PublicKey,
) -> Result<(Box<CommandCompletion>, Value), Refusal> {
    let intent: Intent = serde_json::from_value(intent.clone()).map_err(|e| {
        refuse(
            StatusCode::BAD_REQUEST,
            "invalid_intent",
            format!("invalid channel_rename intent: {e}"),
        )
    })?;
    if let Some(error) = buzz_core::channel::channel_name_error(&intent.new_name) {
        return Err(refuse(StatusCode::BAD_REQUEST, "invalid_intent", error));
    }
    let event = event.ok_or_else(|| {
        refuse(
            StatusCode::BAD_REQUEST,
            "event_required",
            "the completing signer must send its signed kind:9002 rename",
        )
    })?;
    check_event(event, &intent, signer)?;
    // Execution checks the target the proposal recorded against the
    // intent's host on the completion's own connection, so the rename lands
    // in the community a purge will sever it from.
    let host = buzz_core::tenant::normalize_host(&intent.community_host);
    let mut completion = completion;
    let community = completion.confirm_target_host(&host).await.map_err(|e| {
        tracing::warn!(error = %e, "channel_rename target lookup failed");
        refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "community lookup failed",
        )
    })?;
    let community = community.ok_or_else(|| {
        refuse(
            StatusCode::BAD_REQUEST,
            "unknown_community_host",
            "no community is served at this host",
        )
    })?;
    let (completion, write) = state
        .db
        .apply_channel_rename_command(
            completion,
            buzz_db::Scope::Channel(community, intent.channel_id),
            event,
            &intent.expected_name,
            &intent.new_name,
        )
        .await
        .map_err(|e| match e {
            buzz_db::DbError::ChannelNotFound(_) => {
                refuse(StatusCode::NOT_FOUND, "channel_not_found", e.to_string())
            }
            buzz_db::DbError::AccessDenied(message) => {
                refuse(StatusCode::CONFLICT, "rename_refused", message)
            }
            buzz_db::DbError::ChannelNameTaken(_) | buzz_db::DbError::GroupNameTaken(_) => {
                refuse(StatusCode::CONFLICT, "name_taken", e.to_string())
            }
            e => {
                tracing::warn!(error = %e, "channel_rename command failed");
                refuse(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "rename failed",
                )
            }
        })?;
    let receipt = json!({
        "community_host": host,
        "channel_id": intent.channel_id,
        "old_name": intent.expected_name,
        "new_name": intent.new_name,
        "event_id": hex::encode(write.stored.event.id.to_bytes()),
    });
    Ok((completion, receipt))
}

/// `event` must be `signer`'s validly signed kind:9002 for the intent's
/// channel whose only change is the intent's new name.
fn check_event(event: &Event, intent: &Intent, signer: &PublicKey) -> Result<(), Refusal> {
    let bad = |message: &str| refuse(StatusCode::BAD_REQUEST, "invalid_event", message);
    if event.verify().is_err() {
        return Err(bad("the rename event's signature is invalid"));
    }
    if event.kind.as_u16() != KIND_EDIT_METADATA {
        return Err(bad("the rename event must be a kind:9002"));
    }
    if event.pubkey != *signer {
        return Err(bad(
            "the rename event must be signed by the completing operator",
        ));
    }
    let channel = intent.channel_id.to_string();
    let (mut h, mut name) = (0, 0);
    for tag in event.tags.iter() {
        match (tag.kind().to_string().as_str(), tag.content()) {
            ("h", Some(value)) if value == channel => h += 1,
            ("name", Some(value)) if value == intent.new_name => name += 1,
            _ => return Err(bad("the rename event may carry only its h and name tags")),
        }
    }
    if h != 1 || name != 1 {
        return Err(bad(
            "the rename event needs one h tag for the channel and one name tag with the new name",
        ));
    }
    Ok(())
}

/// Publish the renamed channel's discovery events, from current channel
/// state, so a retry never republishes an obsolete name. Whether it
/// published: a failure leaves the effect outstanding for a replay.
pub(super) async fn after_commit(state: &Arc<AppState>, receipt: &Value) -> bool {
    let (Some(host), Some(channel)) = (
        receipt["community_host"].as_str(),
        receipt["channel_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok()),
    ) else {
        tracing::warn!("channel_rename receipt without host or channel");
        return true;
    };
    // Uncached: another pod's warm cache may still serve an archived host.
    let tenant = match crate::tenant::bind_community(&state.db, host).await {
        Ok(tenant) => tenant,
        Err(_) => {
            tracing::warn!(%host, "channel_rename discovery: community lookup failed");
            return false;
        }
    };
    match crate::handlers::side_effects::emit_group_discovery_events(&tenant, state, channel).await
    {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!(channel = %channel, error = %e, "NIP-29 group discovery emission failed");
            false
        }
    }
}

#[cfg(test)]
#[path = "rename_postgres_tests.rs"]
mod postgres_tests;
