//! NIP-SR: tells a signed-in key its own deployment staff role, so a client
//! can decide what to show without asking the admin host.

use axum::{http::StatusCode, Json};
use buzz_core::kind::KIND_STAFF_ROLE;
use serde_json::{json, Value};

use crate::{
    api::{
        admin::{admin_role_str, lookup_admin_principal},
        api_error, internal_error,
    },
    config::AdminAuth,
    state::AppState,
};

pub(super) fn requested(filters: &[Value]) -> bool {
    filters
        .iter()
        .filter_map(|filter| filter.get("kinds")?.as_array())
        .flatten()
        .any(|kind| kind.as_u64() == Some(KIND_STAFF_ROLE.into()))
}

/// Answers with one relay-signed event, whose `role` is null for a key that is
/// not staff. The array is empty when no role applies: the admin API is not
/// configured, or runs in `disabled` mode, where the network vouches for
/// callers instead of their key.
pub(super) async fn query(
    state: &AppState,
    viewer: &nostr::PublicKey,
    request_id: [u8; 32],
    filters: &[Value],
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // Dev mode accepts an unproven key, which could name any staff member.
    if request_id == [0; 32] {
        return Err(api_error(
            StatusCode::UNAUTHORIZED,
            "staff role requires NIP-98",
        ));
    }
    let viewer_hex = viewer.to_hex();
    let own = json!({"kinds": [KIND_STAFF_ROLE], "#p": [viewer_hex]});
    let own_limited = json!({"kinds": [KIND_STAFF_ROLE], "#p": [viewer_hex], "limit": 1});
    if filters != [own] && filters != [own_limited] {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "staff role requires one filter with its kind, your own #p and at most limit 1",
        ));
    }
    let keyed = state
        .config
        .admin
        .as_ref()
        .is_some_and(|admin| matches!(admin.auth, AdminAuth::Nip98));
    if !keyed {
        return Ok(Json(json!([])));
    }
    // A failed lookup is an error, never "not staff".
    let principal = lookup_admin_principal(state, viewer.to_bytes())
        .await
        .map_err(|_| api_error(StatusCode::SERVICE_UNAVAILABLE, "staff role unavailable"))?;
    let role = principal.map(|principal| admin_role_str(principal.role));
    let event = nostr::EventBuilder::new(
        nostr::Kind::Custom(KIND_STAFF_ROLE as u16),
        json!({ "role": role }).to_string(),
    )
    .tags([
        nostr::Tag::identifier(viewer_hex),
        nostr::Tag::public_key(*viewer),
    ])
    // The relay's own key may ask too, and must still be named.
    .allow_self_tagging()
    .sign_with_keys(&state.relay_keypair)
    .map_err(|error| internal_error(&format!("staff role signing: {error}")))?;
    Ok(Json(json!([event])))
}

#[cfg(test)]
mod postgres_tests;
