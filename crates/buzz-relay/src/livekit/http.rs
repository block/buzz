//! Private, body-bound HTTP control requests. No credential enters relay history.
use super::{
    admission::{check_membership_for_admission, AdmissionRefusal, MembershipAdmission},
    transaction::{self, denied},
    ControlError,
};
use crate::{
    api::{
        buzz_v1::auth::{self, Error, Evidence},
        relay_members,
    },
    state::AppState,
};
use axum::{
    body::Bytes,
    extract::{OriginalUri, Path, State},
    http::HeaderMap,
    response::Response,
};
use buzz_huddle_gate::{Key, Party, Room};
use chrono::Utc;
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Join { parent_channel_id: Option<Uuid> },
    Leave { admission: String },
}

pub(crate) async fn handle(
    State(state): State<Arc<AppState>>,
    slot: crate::access::AccessSlot,
    Path(huddle): Path<Uuid>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Result<Response, Error> {
    if body.len() > 4096 {
        return Err(Error::invalid());
    }
    let (principal, evidence) =
        auth::authorize_with_evidence(&state, &slot, &headers, &uri, "POST", Some(&body)).await?;
    let request: Request = serde_json::from_slice(&body).map_err(|_| Error::invalid())?;
    let control = state.livekit.as_ref().ok_or_else(Error::unavailable)?;
    let actor = principal.actor.to_bytes();
    let parent_channel_id = match request {
        Request::Leave { admission } => {
            let parsed = u128::from_str_radix(&admission, 16).map_err(|_| denied())?;
            if format!("{parsed:032x}") != admission {
                return Err(denied());
            }
            control
                .leave(
                    principal.tenant.community().as_uuid().as_u128(),
                    huddle.as_u128(),
                    Key::from_bytes(actor),
                    parsed,
                )
                .await
                .map_err(|_| Error::unavailable())?;
            return auth::response(serde_json::json!({}));
        }
        Request::Join { parent_channel_id } => parent_channel_id,
    };
    let owner = principal.token_owner.or_else(|| {
        relay_members::extract_nip_oa_owner(
            &actor,
            relay_members::extract_auth_tag_header(&headers),
            principal.signed_at,
        )
    });
    // A previously linked agent must never fall back to the human grant table
    // by omitting its owner proof on an open relay or a direct membership path.
    let stored = state
        .db
        .get_agent_channel_policy(principal.tenant.community(), &actor)
        .await
        .map_err(|_| Error::unavailable())?;
    if let Some((_, Some(stored_owner))) = stored {
        if owner.is_none_or(|owner| owner.to_bytes().as_slice() != stored_owner) {
            return Err(denied());
        }
    }
    let admission = check_membership_for_admission(
        &state,
        &principal.tenant,
        huddle,
        &actor,
        parent_channel_id,
    )
    .await
    .map_err(|error| match error {
        AdmissionRefusal::Denied(_) => denied(),
        AdmissionRefusal::Dependency(_) => Error::unavailable(),
    })?;
    let now = Utc::now();
    let mut deadline = now
        .timestamp()
        .checked_add(control.lease().as_secs() as i64)
        .ok_or_else(Error::unavailable)?;
    let mut attributes = HashMap::new();
    let parent = match &admission {
        MembershipAdmission::Existing { parent_channel_id }
        | MembershipAdmission::AutoAddRequired {
            parent_channel_id, ..
        } => parent_channel_id,
    };
    attributes.insert("buzz.parent".into(), parent.to_string());
    if let Some(assertion) = &evidence.assertion {
        for bound in assertion.authority_deadlines() {
            deadline = deadline.min(bound.timestamp());
        }
        attributes.insert(
            "buzz.fi".into(),
            format!(
                "{} {}",
                assertion.identity().issuer(),
                assertion.issued_at().timestamp()
            ),
        );
    }
    if deadline <= now.timestamp() {
        return Err(denied());
    }
    let gate = crate::nip_fi_gate::SessionAdmissionGate::new(
        chrono::DateTime::from_timestamp(deadline, 0).ok_or_else(Error::unavailable)?,
        tokio_util::sync::CancellationToken::new(),
    );
    let owner_bytes = owner.map(|owner| owner.to_bytes());
    let tx = transaction::prepare(
        &state,
        &principal.tenant,
        huddle,
        &actor,
        owner_bytes.as_ref().map(|bytes| bytes.as_slice()),
        &admission,
    )
    .await?;
    auth::recheck(&state, &headers, &principal).await?;
    for key in std::iter::once(principal.actor).chain(owner) {
        let membership = relay_members::check_relay_membership_authoritative(
            &state,
            principal.tenant.community(),
            &key.to_bytes(),
            if key == principal.actor {
                relay_members::extract_auth_tag_header(&headers)
            } else {
                None
            },
            principal.signed_at,
            if key == principal.actor {
                principal.token_owner
            } else {
                None
            },
        )
        .await
        .map_err(|_| Error::unavailable())?;
        if matches!(membership, relay_members::MembershipDecision::Denied) {
            return Err(denied());
        }
        if state
            .db
            .moderation_restriction_state(principal.tenant.community(), &key.to_bytes())
            .await
            .map_err(|_| Error::unavailable())?
            .banned
        {
            return Err(denied());
        }
    }
    recheck_fi(&state, &evidence)?;
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_participant_commit(principal.tenant.community()).await;
    let _permit = gate.acquire_effect().await.map_err(|_| denied())?;
    tx.commit().await.map_err(|_| Error::unavailable())?;
    // A slow commit cannot release an already-expired bearer credential.
    recheck_fi(&state, &evidence)?;
    let party = Party {
        key: Key::from_bytes(actor),
        admission: Uuid::new_v4().as_u128(),
        community: principal.tenant.community().as_uuid().as_u128(),
        owner: owner_bytes.map(Key::from_bytes),
        authorized: true,
    };
    let room = Room::Main {
        community: party.community,
        huddle: huddle.as_u128(),
    };
    let grant = control
        .mint(&party, &room, deadline as u64, attributes)
        .map_err(|error| match error {
            ControlError::Denied => denied(),
            ControlError::Unavailable => Error::unavailable(),
        })?;
    // Correlation comes from the verified NIP-98 event, never a client nonce.
    tracing::debug!(request = %hex::encode(evidence.request), "huddle grant minted");
    auth::response(serde_json::json!({"grant": grant}))
}

fn recheck_fi(state: &AppState, evidence: &Evidence) -> Result<(), Error> {
    if let Some(assertion) = &evidence.assertion {
        if assertion
            .authority_deadlines()
            .iter()
            .any(|deadline| *deadline <= Utc::now())
        {
            return Err(Error::Admission(Box::new(crate::nip_fi_core::http_denial(
                buzz_auth::DenialClass::AuthorizationDenied,
            ))));
        }
        let deny_map = state
            .nip_fi_deny_map
            .as_ref()
            .ok_or_else(Error::unavailable)?;
        if let Some(refusal) =
            crate::nip_fi_core::assertion_denied(deny_map.as_ref(), assertion, Utc::now())
        {
            return Err(Error::Admission(Box::new(crate::nip_fi_core::http_denial(
                refusal.class,
            ))));
        }
    }
    Ok(())
}
