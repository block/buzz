//! Community-owned NIP-FI Nostr allowlist management.

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{RawQuery, State},
    http::{header, HeaderMap, Method, StatusCode},
    Json,
};
use buzz_core::{
    kind::{KIND_NIP_FI_ALLOWLIST_ADD, KIND_NIP_FI_ALLOWLIST_REMOVE},
    TenantContext,
};
use buzz_db::Scope;
use nostr::{Event, PublicKey, Timestamp};
use serde_json::{json, Value};

use crate::access::{AccessSlot, AuthMethod, AuthReason, AuthResult};
use crate::state::AppState;
use buzz_core::nip_fi::MAX_COMMAND_AGE_SECONDS;

use super::{api_error, bridge};

/// Signed bootstrap for unbound communities. JWT-bound communities also require FI.
pub(crate) const PATH: &str = "/api/nip-fi/allowlist";

type Error = (StatusCode, Json<Value>);

struct Command {
    target: PublicKey,
    add: bool,
}

fn parse_command(event: &Event, expected_audience: &str, now: u64) -> Option<Command> {
    let add = match u32::from(event.kind.as_u16()) {
        KIND_NIP_FI_ALLOWLIST_ADD => true,
        KIND_NIP_FI_ALLOWLIST_REMOVE => false,
        _ => return None,
    };
    if !event.content.is_empty()
        || event.created_at.as_secs().abs_diff(now) > MAX_COMMAND_AGE_SECONDS
        || event.tags.len() != 2
    {
        return None;
    }

    let mut target = None;
    let mut audience = None;
    for tag in event.tags.iter() {
        match tag.as_slice() {
            [name, value] if name == "p" && target.is_none() => {
                // The signed p tag must use canonical lowercase hex.
                if value.bytes().any(|byte| byte.is_ascii_uppercase()) {
                    return None;
                }
                let key = PublicKey::from_hex(value).ok()?;
                key.xonly().ok()?;
                target = Some(key);
            }
            [name, value] if name == "aud" && audience.is_none() => {
                audience = Some(value.as_str());
            }
            _ => return None,
        }
    }
    if audience != Some(expected_audience) || event.verify().is_err() {
        return None;
    }
    Some(Command {
        target: target?,
        add,
    })
}

#[allow(clippy::result_large_err)] // Preserve Axum responses, including NIP-FI challenge headers.
async fn authenticate(
    state: &AppState,
    slot: &AccessSlot,
    headers: &HeaderMap,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> axum::response::Result<(TenantContext, PublicKey)> {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let binding = crate::nip_fi_policy::resolve(state, headers)
        .await
        .map_err(|response| match response.status() {
            StatusCode::NOT_FOUND => api_error(StatusCode::NOT_FOUND, "community_not_found"),
            _ => api_error(StatusCode::SERVICE_UNAVAILABLE, "authorization_unavailable"),
        })?;
    let tenant = binding
        .tenant(host)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "community_not_found"))?;
    if headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
        slot.finish(AuthResult::Failed("invalid_authorization"));
        return Err(api_error(StatusCode::UNAUTHORIZED, "invalid_authorization").into());
    }
    let url = bridge::nip98_expected_url(&state.config.relay_url, &tenant, path);
    let proof = bridge::verify_bridge_auth_with_options(
        slot,
        headers,
        method,
        &url,
        body,
        true,
        body.is_some(),
    )?;
    slot.attempt(AuthMethod::Nip98, Some(proof.pubkey), true);
    // Bootstrap only when there is no JWT binding. Off deployments can
    // have bindings even though they do not build a resolver snapshot.
    use crate::nip_fi_config::CommunitySource;
    let config = &state.config.nip_fi;
    let bound = match config.source {
        CommunitySource::Env => config
            .env_management_bound(tenant.host())
            .map_err(|class| {
                slot.finish(AuthResult::Denied(AuthReason::AuthorizationUnavailable));
                crate::nip_fi_core::http_denial(class)
            })?,
        CommunitySource::Database => !state
            .db
            .lookup_nip_fi_binding_by_host(Scope::Fleet, tenant.host())
            .await
            .map_err(|error| unavailable(slot, error))?
            .filter(|binding| binding.active)
            .ok_or_else(|| api_error(StatusCode::SERVICE_UNAVAILABLE, "authorization_unavailable"))?
            .issuers
            .is_empty(),
    };
    let token_owner = if bound {
        use crate::nip_fi_http::{admit_nip_fi_http, Nip98Proof};
        let mode = config.mode.with_requirement(true);
        let deny_map = state
            .nip_fi_deny_map
            .as_deref()
            .filter(|_| mode.enforces())
            .ok_or_else(|| {
                slot.finish(AuthResult::Denied(AuthReason::AuthorizationUnavailable));
                crate::nip_fi_core::http_denial(buzz_auth::DenialClass::AuthorizationUnavailable)
            })?;
        // Only the external issuer can authorize management of its fallback.
        let admission = admit_nip_fi_http(
            slot,
            headers,
            || Ok(Nip98Proof::new(proof.pubkey, ())),
            state.nip_fi_jwt_communities(),
            state.nip_fi_verifier.as_deref(),
            mode,
            deny_map,
            Some(state),
        )
        .await?;
        admission.record(slot, AuthMethod::Nip98);
        admission.token_owner()
    } else {
        None
    };
    bridge::enforce_http_admission(state, &tenant, &proof.pubkey).await?;
    bridge::check_nip98_replay(state, &tenant, proof.event_id_bytes)
        .await
        .map_err(|error| {
            slot.finish(error.auth_result());
            Error::from(error)
        })?;
    if token_owner.is_some() {
        // A direct admin still has to satisfy the agent owner's ban and
        // association checks. The roster role below remains the signer's.
        super::relay_members::enforce_relay_membership(
            state,
            &tenant,
            proof.pubkey.as_bytes(),
            None,
            None,
            token_owner,
        )
        .await
        .inspect_err(|refusal| slot.finish(refusal.auth_result()))?;
    } else {
        let restriction = state
            .db
            .moderation_restriction_state(Scope::Home(tenant.community()), proof.pubkey.as_bytes())
            .await
            .map_err(|error| unavailable(slot, error))?;
        if restriction.banned {
            slot.finish(AuthResult::Denied(AuthReason::Banned));
            return Err(api_error(StatusCode::FORBIDDEN, "authorization_denied").into());
        }
    }
    Ok((tenant, proof.pubkey))
}

fn unavailable(slot: &AccessSlot, error: buzz_db::DbError) -> Error {
    tracing::warn!(error_kind = %error.kind(), "community allowlist unavailable");
    slot.finish(AuthResult::Denied(AuthReason::AuthorizationUnavailable));
    api_error(StatusCode::SERVICE_UNAVAILABLE, "authorization_unavailable")
}

fn bad_request(slot: &AccessSlot, reason: &'static str) -> Error {
    slot.finish(AuthResult::Failed(reason));
    api_error(StatusCode::BAD_REQUEST, reason)
}

fn denied(slot: &AccessSlot) -> Error {
    slot.finish(AuthResult::Denied(AuthReason::NotRelayAdmin));
    api_error(StatusCode::FORBIDDEN, "authorization_denied")
}

#[allow(clippy::result_large_err)] // Preserve Axum responses, including NIP-FI challenge headers.
pub(crate) async fn read(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    method: Method,
) -> axum::response::Result<Json<Value>> {
    if method != Method::GET {
        return Err(api_error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed").into());
    }
    if query.is_some() {
        return Err(bad_request(&slot, "invalid_request").into());
    }
    let (tenant, actor) = authenticate(&state, &slot, &headers, "GET", PATH, None).await?;
    let (enabled, keys) = state
        .db
        .read_nip_fi_allowlist(Scope::Home(tenant.community()), actor.as_bytes())
        .await
        .map_err(|error| unavailable(&slot, error))?
        .ok_or_else(|| denied(&slot))?;
    let keys: Vec<_> = keys.into_iter().map(hex::encode).collect();
    slot.finish(AuthResult::Success);
    Ok(Json(json!({ "enabled": enabled, "keys": keys })))
}

#[allow(clippy::result_large_err)] // Preserve Axum responses, including NIP-FI challenge headers.
pub(crate) async fn write(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> axum::response::Result<Json<Value>> {
    if query.is_some() {
        return Err(bad_request(&slot, "invalid_request").into());
    }
    let (tenant, actor) = authenticate(&state, &slot, &headers, "POST", PATH, Some(&body)).await?;
    let event: Event =
        serde_json::from_slice(&body).map_err(|_| bad_request(&slot, "invalid_event"))?;
    if event.pubkey != actor {
        slot.finish(AuthResult::Denied(AuthReason::KeyMismatch));
        return Err(api_error(StatusCode::FORBIDDEN, "authorization_denied").into());
    }
    let audience = crate::nip_fi_nostr_policy::audience(&tenant)
        .ok_or_else(|| bad_request(&slot, "invalid_community_audience"))?;
    let command = parse_command(&event, &audience, Timestamp::now().as_secs())
        .ok_or_else(|| bad_request(&slot, "invalid_event"))?;
    if command.add && !state.config.nip_fi_virtual_issuer {
        return Err(denied(&slot).into());
    }
    let (role, outcome) = state
        .db
        .mutate_nip_fi_allowlist(
            Scope::Home(tenant.community()),
            actor.as_bytes(),
            command.target.as_bytes(),
            event.id.as_bytes(),
            event.created_at.as_secs(),
            command.add,
        )
        .await
        .map_err(|error| unavailable(&slot, error))?;
    crate::conformance::nip_fi::edit(
        state.fi_tracer.as_ref(),
        &audience,
        &command.target,
        event.id.as_bytes(),
        command.add,
        role,
        &outcome,
    );
    match outcome {
        buzz_db::nip_fi_virtual::NipFiAllowlistMutation::Applied { retired } => {
            if let Some(retired) = retired {
                crate::nip_fi_virtual_trust::revoke_virtual_grant(&state, &retired);
            }
            slot.finish(AuthResult::Success);
            Ok(Json(json!({ "accepted": true })))
        }
        buzz_db::nip_fi_virtual::NipFiAllowlistMutation::Denied => Err(denied(&slot).into()),
        buzz_db::nip_fi_virtual::NipFiAllowlistMutation::Disabled => {
            slot.finish(AuthResult::Denied(AuthReason::AllowlistDenied));
            Err(api_error(StatusCode::FORBIDDEN, "allowlist_disabled").into())
        }
        buzz_db::nip_fi_virtual::NipFiAllowlistMutation::Replayed => {
            slot.finish(AuthResult::Failed("allowlist_command_replay"));
            Err(api_error(StatusCode::CONFLICT, "event_replayed").into())
        }
        buzz_db::nip_fi_virtual::NipFiAllowlistMutation::Expired => {
            slot.finish(AuthResult::Failed("allowlist_command_expired"));
            Err(api_error(StatusCode::BAD_REQUEST, "invalid_event").into())
        }
        buzz_db::nip_fi_virtual::NipFiAllowlistMutation::Full => {
            slot.finish(AuthResult::Failed("allowlist_full"));
            Err(api_error(StatusCode::CONFLICT, "allowlist_full").into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    const AUDIENCE: &str = "https://team.example.org";
    const NOW: u64 = 500;

    fn signed_command(
        kind: u32,
        signer: &Keys,
        tags: Vec<Tag>,
        content: &str,
        created_at: u64,
    ) -> Event {
        EventBuilder::new(Kind::Custom(kind as u16), content)
            .tags(tags)
            .custom_created_at(Timestamp::from_secs(created_at))
            .sign_with_keys(signer)
            .unwrap()
    }

    #[test]
    fn direct_commands_require_exact_audience_freshness_and_signature() {
        let signer = Keys::generate();
        // Fixed valid key with alphabetic digits for the case check.
        let target =
            PublicKey::from_hex("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
                .unwrap();
        let tags = vec![
            Tag::parse(["p", target.to_hex().as_str()]).unwrap(),
            Tag::parse(["aud", AUDIENCE]).unwrap(),
        ];
        for (kind, add) in [
            (KIND_NIP_FI_ALLOWLIST_ADD, true),
            (KIND_NIP_FI_ALLOWLIST_REMOVE, false),
        ] {
            let mut uppercase = tags.clone();
            uppercase[0] = Tag::parse(["p", &target.to_hex().to_ascii_uppercase()]).unwrap();
            let noncanonical = signed_command(kind, &signer, uppercase, "", NOW);
            assert!(
                parse_command(&noncanonical, AUDIENCE, NOW).is_none(),
                "uppercase target"
            );

            let event = signed_command(kind, &signer, tags.clone(), "", NOW);
            let command = parse_command(&event, AUDIENCE, NOW).unwrap();
            assert_eq!(command.target, target);
            assert_eq!(command.add, add);
            assert!(parse_command(&event, "https://other.example.org", NOW).is_none());
            assert!(parse_command(&event, AUDIENCE, NOW + MAX_COMMAND_AGE_SECONDS + 1).is_none());

            let mut invalid_signature = event;
            invalid_signature.sig =
                signed_command(kind, &Keys::generate(), tags.clone(), "", NOW).sig;
            assert!(parse_command(&invalid_signature, AUDIENCE, NOW).is_none());
        }
        let mut duplicate = tags.clone();
        duplicate.push(tags[0].clone());
        let invalid = [
            signed_command(KIND_NIP_FI_ALLOWLIST_ADD, &signer, duplicate, "", NOW),
            signed_command(
                KIND_NIP_FI_ALLOWLIST_ADD,
                &signer,
                tags.clone(),
                "note",
                NOW,
            ),
            signed_command(1, &signer, tags.clone(), "", NOW),
            signed_command(
                KIND_NIP_FI_ALLOWLIST_ADD,
                &signer,
                tags,
                "",
                NOW + MAX_COMMAND_AGE_SECONDS + 1,
            ),
        ];
        for event in invalid {
            assert!(parse_command(&event, AUDIENCE, NOW).is_none());
        }
    }
}
