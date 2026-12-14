use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use buzz_db::{DbError, Scope};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::{access::AccessSlot, state::AppState};

use super::{api_error, bridge, db_read_error};

#[cfg(test)]
mod postgres_tests;

pub(crate) const LATEST_PATH: &str = "/channels/latest-public-post";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    channel: Uuid,
    /// Only a request that asks for the text gets it, so a client that
    /// approved only a reference never receives it.
    #[serde(default)]
    include_content: bool,
}

/// Return the latest post in one public channel to a signed-in member, with
/// its text only when the request asks for it.
pub(crate) async fn latest(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (tenant, reader) =
        match bridge::authenticate_member_post(&state, &slot, &headers, LATEST_PATH, &body).await {
            Ok(admitted) => admitted,
            Err(response) => return response,
        };
    let Ok(Request {
        channel,
        include_content,
    }) = serde_json::from_slice(&body)
    else {
        return api_error(StatusCode::BAD_REQUEST, "expected a channel UUID").into_response();
    };
    let community = tenant.community();
    let post = match state
        .db
        .latest_public_channel_post(Scope::Channel(community, channel))
        .await
    {
        Ok(post) => post,
        Err(DbError::ChannelNotFound(_)) => {
            return api_error(StatusCode::NOT_FOUND, "public channel unavailable").into_response();
        }
        Err(error) => return db_read_error("public post lookup", &error).into_response(),
    };
    Json(json!({
        "version": 1,
        "community_id": community.as_uuid(),
        "channel_id": channel,
        "reader": reader.to_hex(),
        "post": post.map(|post| {
            let mut reference = json!({
                "id": hex::encode(post.id),
                "created_at": post.created_at.timestamp(),
            });
            if include_content {
                reference["content"] = post.content.into();
            }
            reference
        }),
    }))
    .into_response()
}
