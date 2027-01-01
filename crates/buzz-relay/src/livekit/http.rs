//! Private, body-bound HTTP control requests. No credential enters relay history.
use super::{
    admission::{check_membership_for_admission, AdmissionRefusal, MembershipAdmission},
    presence::{ADMITTED, FI_GRANT},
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
    http::{header::RETRY_AFTER, HeaderMap, HeaderValue, StatusCode},
    response::Response,
};
use buzz_db::Scope;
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
    SideRooms { admission: String },
    Renew { admission: String },
}

/// Shortens the `Retry-After` of a 503. Clients renew with half their lease
/// left, so `/buzz/v1`'s 60 s would retry as a default 120 s lease ends.
pub(crate) async fn retry_within_lease(mut response: Response) -> Response {
    if response.status() == StatusCode::SERVICE_UNAVAILABLE {
        response
            .headers_mut()
            .insert(RETRY_AFTER, HeaderValue::from_static("5"));
    }
    response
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
    // Read before any authority, so a close during this request covers the seat.
    let received = Utc::now();
    let (principal, evidence) =
        auth::authorize_with_evidence(&state, &slot, &headers, &uri, "POST", Some(&body)).await?;
    let request: Request = serde_json::from_slice(&body).map_err(|_| Error::invalid())?;
    let control = state.livekit.get().ok_or_else(Error::unavailable)?;
    let actor = principal.actor.to_bytes();
    let renewing = matches!(request, Request::Renew { .. });
    let (parent_channel_id, side_id) = match request {
        Request::Leave { admission } => {
            let parsed = parse_admission(&admission)?;
            control
                .leave(
                    &evidence.request,
                    principal.tenant.community().as_uuid().as_u128(),
                    huddle.as_u128(),
                    Key::from_bytes(actor),
                    parsed,
                )
                .await
                .map_err(|_| Error::unavailable())?;
            return auth::response(serde_json::json!({}));
        }
        Request::Join { parent_channel_id } => (parent_channel_id, None),
        Request::SideRooms { admission } | Request::Renew { admission } => {
            (None, Some(parse_admission(&admission)?))
        }
    };
    let owner = principal.token_owner.map(|owner| owner.key).or_else(|| {
        relay_members::extract_nip_oa_owner(
            &actor,
            relay_members::extract_auth_tag_header(&headers),
            principal.signed_at,
        )
    });
    // A Client allowlist grant never admits an agent, however it is proven.
    if crate::nip_fi_core::virtual_owner_conflict(evidence.assertion.as_ref(), owner.is_some()) {
        return Err(fi_denied());
    }
    // A previously linked agent must never fall back to the human grant table
    // by omitting its owner proof on an open relay or a direct membership path.
    let stored = state
        .db
        .get_agent_channel_policy(Scope::Home(principal.tenant.community()), &actor)
        .await
        .map_err(|_| Error::unavailable())?;
    if let Some((_, Some(stored_owner))) = stored {
        if owner.is_none_or(|owner| owner.to_bytes().as_slice() != stored_owner) {
            return Err(denied());
        }
    }
    let side = match side_id {
        Some(id) => {
            let side = control
                .side_admission(
                    &state,
                    principal.tenant.community().as_uuid().as_u128(),
                    huddle,
                    Key::from_bytes(actor),
                    id,
                )
                .await
                .map_err(control_error)?;
            if side.holder.party.owner != owner.map(|key| Key::from_bytes(key.to_bytes())) {
                return Err(denied());
            }
            Some(side)
        }
        None => None,
    };
    let admission = if let Some(side) = &side {
        MembershipAdmission::Existing {
            parent_channel_id: side.holder.parent,
        }
    } else {
        check_membership_for_admission(&state, &principal.tenant, huddle, &actor, parent_channel_id)
            .await
            .map_err(|error| match error {
                AdmissionRefusal::Denied(_) => denied(),
                AdmissionRefusal::Dependency(_) => Error::unavailable(),
            })?
    };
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
    attributes.insert(ADMITTED.into(), received.timestamp_millis().to_string());
    if let Some(assertion) = &evidence.assertion {
        for bound in assertion.authority_deadlines() {
            deadline = deadline.min(bound.timestamp());
        }
        // Rounded up: a cutoff is whole seconds, so it compares the same.
        let issued = assertion.issued_at();
        let issued_s = issued.timestamp() + i64::from(issued.timestamp_subsec_nanos() > 0);
        let mut fi = format!("{} {issued_s}", assertion.identity().issuer());
        if let Some(owner) = assertion.owner() {
            fi.push(' ');
            fi.push_str(&owner.to_hex());
        }
        // Sweeps recheck this grant, as each frame of a socket would.
        if let Some(generation) = assertion.grant_generation() {
            fi.push_str(&format!(" {FI_GRANT}{generation}"));
        }
        attributes.insert("buzz.fi".into(), fi);
    }
    if deadline <= now.timestamp() {
        return Err(denied());
    }
    let gate = crate::nip_fi_gate::SessionAdmissionGate::new(
        chrono::DateTime::from_timestamp(deadline, 0).ok_or_else(Error::unavailable)?,
        tokio_util::sync::CancellationToken::new(),
    );
    let owner_bytes = owner.map(|owner| owner.to_bytes());
    let mut party = Party {
        key: Key::from_bytes(actor),
        admission: side_id.unwrap_or_else(|| Uuid::new_v4().as_u128()),
        community: principal.tenant.community().as_uuid().as_u128(),
        owner: owner_bytes.map(Key::from_bytes),
        authorized: true,
        timed_out: false,
    };
    let renewal = if renewing {
        Some(
            control
                .plan_renewal(
                    &state,
                    huddle,
                    party,
                    now.timestamp() as u64,
                    deadline as u64,
                    &attributes,
                )
                .await
                .map_err(control_error)?,
        )
    } else {
        None
    };
    // LiveKit refuses a seat past the cap only after this relay has answered.
    // Ask first, so someone who can't join doesn't become a member.
    if matches!(admission, MembershipAdmission::AutoAddRequired { .. })
        && control
            .full(party.community, huddle.as_u128())
            .await
            .map_err(control_error)?
    {
        return Err(Error::new(StatusCode::CONFLICT, "huddle_full"));
    }
    // Shared HTTP admission may persist an owner link. Finish that precheck
    // before taking channel locks or retaining a pooled connection.
    auth::recheck(&state, &headers, &principal).await?;
    let mut tx = transaction::prepare(
        &state,
        &principal.tenant,
        huddle,
        &actor,
        owner_bytes.as_ref().map(|bytes| bytes.as_slice()),
        &admission,
    )
    .await?;
    // Commit-time authority reads share the admitted transaction. Acquiring
    // from the pool here deadlocks a burst once every connection holds a tx.
    // Membership and restrictions decide a raise: read every key's in one
    // statement so no answer mixes two moments.
    let delegated = principal.token_owner.is_some() || state.config.allow_nip_oa_auth;
    let keys: Vec<[u8; 32]> = std::iter::once(principal.actor)
        .chain(owner)
        .map(|key| key.to_bytes())
        .collect();
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_huddle_mint_authority_read(principal.tenant.community()).await;
    let (members_only, reads) = buzz_db::moderation::membership_and_restrictions_in_transaction(
        &mut tx,
        &keys.iter().map(|key| key.as_slice()).collect::<Vec<_>>(),
    )
    .await
    .map_err(|_| Error::unavailable())?;
    if let Some(stored_owner) = reads.first().and_then(|read| read.agent_owner.as_deref()) {
        if owner_bytes.as_ref().map(|bytes| bytes.as_slice()) != Some(stored_owner) {
            return Err(denied());
        }
    }
    let owner_member = reads.get(1).is_some_and(|read| read.relay_member);
    for (i, read) in reads.iter().enumerate() {
        if (state.config.require_relay_membership || members_only)
            && !read.relay_member
            && !(i == 0 && delegated && owner_member)
        {
            return Err(denied());
        }
        if read.restriction.banned {
            return Err(denied());
        }
        party.timed_out |= read.restriction.active_timeout(Utc::now()).is_some();
    }
    recheck_fi(&state, &evidence)?;
    // Hold the captured grant through commit, so a removed key never gains a
    // membership row. A token minted just before a removal can still connect
    // after the removal's sweep; the join webhook or next tick evicts that seat.
    if let Some(assertion) = evidence
        .assertion
        .as_ref()
        .filter(|a| a.is_virtual_issuer())
    {
        let grant = crate::nip_fi_core::captured_grant(assertion).ok_or_else(Error::unavailable)?;
        if !grant
            .lock_current(&mut tx)
            .await
            .map_err(|_| Error::unavailable())?
        {
            return Err(fi_denied());
        }
    }
    if renewal.is_none() {
        #[cfg(test)]
        crate::nip_fi_test_hooks::before_huddle_owner_lock(principal.tenant.community()).await;
        // The actor may have been bound as an agent since the read above. Hold
        // off a bind until commit, so none lands on a new member or mint. A
        // renewal adds neither, and the bind's own sweep judges its seat.
        let stored = buzz_db::user::lock_agent_owner_in_transaction(&mut tx, &actor)
            .await
            .map_err(|_| Error::unavailable())?;
        if stored.is_some_and(|stored| owner_bytes.is_none_or(|owner| stored != owner)) {
            return Err(denied());
        }
    }
    #[cfg(test)]
    crate::nip_fi_test_hooks::before_participant_commit(principal.tenant.community()).await;
    if renewal.is_none() {
        // A join refused by a known outage must not leave a new member behind.
        control.ready().map_err(control_error)?;
    }
    let _permit = gate.acquire_effect().await.map_err(|_| denied())?;
    tx.commit().await.map_err(|_| Error::unavailable())?;
    if matches!(admission, MembershipAdmission::AutoAddRequired { .. }) {
        // Admission cached this key as a non-member. Drop that on every pod, or
        // the huddle's chat refuses the new member until the entry expires.
        state.invalidate_added_membership(&principal.tenant, huddle, &actor);
    }
    // A slow commit cannot release an already-expired bearer credential.
    recheck_fi(&state, &evidence)?;
    if let Some(mut plan) = renewal {
        // Only a decision made before expiry may be applied late.
        if plan.old_deadline <= Utc::now().timestamp() as u64 {
            return Err(denied());
        }
        plan.apply_timeout(party.timed_out);
        control.trace_renew(&evidence.request, &plan);
        let deadline = control
            .apply_renewal(&evidence.request, plan)
            .await
            .map_err(control_error)?;
        return auth::response(serde_json::json!({"deadline":deadline}));
    }
    if let Some(side) = side {
        let mut grants = Vec::new();
        for agent in side.agents {
            let room = Room::Side {
                community: party.community,
                huddle: huddle.as_u128(),
                agent: agent.party,
            };
            let bound = (deadline as u64)
                .min(side.holder.deadline)
                .min(agent.deadline);
            grants.push(
                control
                    .mint(&evidence.request, &party, &room, bound, attributes.clone())
                    .map_err(control_error)?,
            );
        }
        recheck_fi(&state, &evidence)?;
        tracing::debug!(request = %hex::encode(evidence.request), "huddle side grants minted");
        return auth::response(serde_json::json!({"grants":grants}));
    }
    let room = Room::Main {
        community: party.community,
        huddle: huddle.as_u128(),
    };
    let grant = control
        .mint(
            &evidence.request,
            &party,
            &room,
            deadline as u64,
            attributes,
        )
        .map_err(|error| match error {
            ControlError::Denied => denied(),
            ControlError::Unavailable => Error::unavailable(),
        })?;
    // Correlation comes from the verified NIP-98 event, never a client nonce.
    tracing::debug!(request = %hex::encode(evidence.request), "huddle grant minted");
    auth::response(serde_json::json!({"grant": grant}))
}

fn parse_admission(raw: &str) -> Result<u128, Error> {
    let value = u128::from_str_radix(raw, 16).map_err(|_| denied())?;
    if format!("{value:032x}") != raw {
        return Err(denied());
    }
    Ok(value)
}

fn control_error(error: ControlError) -> Error {
    match error {
        ControlError::Denied => denied(),
        ControlError::Unavailable => Error::unavailable(),
    }
}

fn fi_denied() -> Error {
    Error::Admission(Box::new(crate::nip_fi_core::http_denial(
        buzz_auth::DenialClass::AuthorizationDenied,
    )))
}

fn recheck_fi(state: &AppState, evidence: &Evidence) -> Result<(), Error> {
    if let Some(assertion) = &evidence.assertion {
        if assertion
            .authority_deadlines()
            .iter()
            .any(|deadline| *deadline <= Utc::now())
        {
            return Err(fi_denied());
        }
        // Virtual issuers revoke through grants, never the deny map.
        if assertion.is_virtual_issuer() {
            return Ok(());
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
