//! `POST /agent-bindings`: bind a pending agent key to a group (NIP-OA,
//! "Group ownership").
//!
//! The NIP-98 signer is the agent key, which proves possession of it. The body
//! carries a kind:24246 request signed by a member of the group. The
//! community comes from Host, and the route is exempt from community
//! membership because a fresh key is not a member yet.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::Json,
};
use buzz_core::kind::{KIND_AGENT_BINDING_REQUEST, KIND_AGENT_OWNERSHIP};
use buzz_core::TenantContext;
use buzz_db::agent_binding::{
    group_address, AgentGroupBinding, BindOutcome, BindRefusal, BindRequest,
};
use nostr::{Event, PublicKey};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{api_error, bridge, internal_error};
use crate::access::AccessSlot;
use crate::AppState;

/// The route's path.
pub(crate) const PATH: &str = "/agent-bindings";

/// How far a request's `created_at` may be from the relay's clock. Longer than
/// NIP-98's window because a person signs the request before the agent's
/// service submits it.
const REQUEST_WINDOW_SECS: u64 = 300;

const MAX_REF_LEN: usize = 256;

#[derive(Deserialize)]
struct BindBody {
    request: Event,
}

/// The agent key that signed the NIP-98 proof, and the endpoint URL it signed.
struct Submitter {
    agent: PublicKey,
    url: String,
}

/// A request that passed every check that needs no database.
#[derive(Debug, PartialEq, Eq)]
struct CheckedRequest {
    group: Uuid,
    reference: Option<String>,
}

/// Bind the NIP-98 signer's key to the group named by the body's request.
pub async fn bind_agent(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    if !state.config.agent_binding_protection || !state.config.agent_bindings {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "agent bindings are not enabled on this relay",
        ));
    }
    let (tenant, submitter) = authenticate(&state, &slot, &headers, &body).await?;
    let BindBody { request } = serde_json::from_slice(&body)
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, &format!("invalid body: {e}")))?;
    let checked = check_request(
        &request,
        &submitter,
        &state.relay_keypair.public_key(),
        nostr::Timestamp::now().as_secs(),
    )
    .map_err(|reason| api_error(StatusCode::BAD_REQUEST, &reason))?;
    let outcome = state
        .db
        .bind_agent_to_group(
            buzz_db::Scope::Home(tenant.community()),
            BindRequest {
                agent_pubkey: &submitter.agent.to_bytes(),
                group_channel_id: checked.group,
                creator_pubkey: &request.pubkey.to_bytes(),
                request_event_id: request.id.as_bytes(),
                reference: checked.reference.as_deref(),
            },
            &state.relay_keypair,
        )
        .await
        .map_err(|e| internal_error(&format!("agent binding: {e}")))?;
    answer(&state, &tenant, outcome).await
}

/// Answer a refusal with its status, or a binding with 201 when it is new and
/// 200 when it existed, after fanning out a new receipt.
async fn answer(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    outcome: BindOutcome,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let (binding, receipt, created) = match outcome {
        BindOutcome::Refused(refusal) => {
            return Err(api_error(refusal_status(refusal), refusal.code()))
        }
        BindOutcome::Bound {
            binding,
            receipt,
            created,
        } => (binding, receipt, created),
    };
    if created {
        state.disconnect_pubkey_clusterwide(
            tenant,
            &binding.agent_pubkey,
            &receipt.event.id.to_hex(),
            "restricted: group-owned agent credentials required",
        );
        crate::handlers::event::dispatch_persistent_event(
            tenant,
            state,
            &receipt,
            KIND_AGENT_OWNERSHIP,
            &state.relay_keypair.public_key().to_hex(),
            None,
        )
        .await;
    }
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let body = json!({ "binding": binding_json(&binding), "event": receipt.event });
    Ok((status, Json(body)))
}

/// Verify the agent key's NIP-98 proof for this community and record its
/// event id in the shared replay set. Returns the community and the
/// submitter.
async fn authenticate(
    state: &Arc<AppState>,
    slot: &AccessSlot,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(buzz_core::TenantContext, Submitter), (StatusCode, Json<Value>)> {
    let raw_host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let tenant = crate::tenant::bind_community(&**state, raw_host)
        .await
        .map_err(|_| {
            api_error(
                StatusCode::NOT_FOUND,
                "relay: no community is configured for this host",
            )
        })?;
    let url = bridge::nip98_expected_url(&state.config.relay_url, &tenant, PATH);
    let bridge::VerifiedBridgeAuth {
        pubkey,
        event_id_bytes,
        ..
    } = bridge::verify_nip98_exempt_agent_binding(slot, headers, &url, body)?;
    slot.attempt(crate::access::AuthMethod::Nip98, Some(pubkey), true);
    slot.in_community(tenant.community());
    slot.gate(
        bridge::check_nip98_replay(state, &tenant, event_id_bytes).await,
        bridge::ReplayRejection::auth_result,
    )?;
    slot.finish(crate::access::AuthResult::Success);
    Ok((tenant, Submitter { agent: pubkey, url }))
}

/// Check a kind:24246 request against the agent key that submitted it.
fn check_request(
    request: &Event,
    submitter: &Submitter,
    relay: &PublicKey,
    now: u64,
) -> Result<CheckedRequest, String> {
    if request.kind.as_u16() as u32 != KIND_AGENT_BINDING_REQUEST {
        return Err("request must be kind 24246".into());
    }
    request
        .verify()
        .map_err(|_| "request signature is invalid".to_string())?;
    if request.created_at.as_secs().abs_diff(now) > REQUEST_WINDOW_SECS {
        return Err("request created_at is outside the allowed window".into());
    }
    if single_tag(request, "op")? != Some("bind") {
        return Err("request op must be bind".into());
    }
    if single_tag(request, "u")? != Some(submitter.url.as_str()) {
        return Err("request u tag must name this endpoint".into());
    }
    if single_tag(request, "p")? != Some(submitter.agent.to_hex().as_str()) {
        return Err("request p tag must name the agent key that signs the HTTP request".into());
    }
    let address = single_tag(request, "a")?.ok_or("request needs an a tag")?;
    let group = address
        .rsplit_once(':')
        .and_then(|(_, id)| Uuid::parse_str(id).ok())
        .filter(|group| group_address(relay, *group) == address)
        .ok_or("request a tag must name a group on this relay")?;
    let reference = single_tag(request, "ref")?;
    if reference.is_some_and(|r| r.is_empty() || r.len() > MAX_REF_LEN) {
        return Err(format!("request ref must be 1 to {MAX_REF_LEN} bytes"));
    }
    Ok(CheckedRequest {
        group,
        reference: reference.map(str::to_owned),
    })
}

/// The value of the request's only `name` tag; an error when it repeats.
fn single_tag<'a>(event: &'a Event, name: &str) -> Result<Option<&'a str>, String> {
    let mut values = event
        .tags
        .iter()
        .filter(|tag| tag.kind().to_string() == name)
        .map(|tag| tag.content().unwrap_or(""));
    let first = values.next();
    if values.next().is_some() {
        return Err(format!("request has more than one {name} tag"));
    }
    Ok(first)
}

fn refusal_status(refusal: BindRefusal) -> StatusCode {
    match refusal {
        BindRefusal::BindingConflict | BindRefusal::BindingRetired => StatusCode::CONFLICT,
        BindRefusal::NotGroupMember
        | BindRefusal::GroupUnavailable
        | BindRefusal::AgentKeyNotFresh => StatusCode::FORBIDDEN,
    }
}

fn binding_json(binding: &AgentGroupBinding) -> Value {
    json!({
        "agent": hex::encode(&binding.agent_pubkey),
        "group": binding.group_channel_id,
        "state": binding.state.as_str(),
        "binding_id": binding.binding_id,
        "rev": binding.rev,
        "creator": hex::encode(&binding.creator_pubkey),
        "request": hex::encode(&binding.request_event_id),
        "ref": binding.reference,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    const URL: &str = "https://example.org/agent-bindings";

    fn request(keys: &Keys, kind: u16, created_at: u64, tags: &[(&str, &str)]) -> Event {
        EventBuilder::new(Kind::Custom(kind), "")
            .tags(tags.iter().map(|(k, v)| Tag::parse([*k, *v]).expect("tag")))
            .custom_created_at(nostr::Timestamp::from(created_at))
            .sign_with_keys(keys)
            .expect("sign")
    }

    fn replaced<'a>(
        tags: &[(&'a str, &'a str)],
        index: usize,
        value: &'a str,
    ) -> Vec<(&'a str, &'a str)> {
        let mut tags = tags.to_vec();
        tags[index].1 = value;
        tags
    }

    /// Mutation: drop any one check in `check_request` → RED.
    #[test]
    fn a_request_must_name_this_endpoint_agent_and_relay_group() {
        let (creator, agent, relay) = (Keys::generate(), Keys::generate(), Keys::generate());
        let group = Uuid::new_v4();
        let address = group_address(&relay.public_key(), group);
        let other_relay = group_address(&Keys::generate().public_key(), group);
        let agent_hex = agent.public_key().to_hex();
        let stranger = Keys::generate().public_key().to_hex();
        let long_ref = "x".repeat(MAX_REF_LEN + 1);
        let now = 1_000_000;
        let kind = KIND_AGENT_BINDING_REQUEST as u16;
        let submitter = Submitter {
            agent: agent.public_key(),
            url: URL.to_owned(),
        };
        let check = |event: &Event| check_request(event, &submitter, &relay.public_key(), now);
        let good = vec![
            ("op", "bind"),
            ("u", URL),
            ("p", agent_hex.as_str()),
            ("a", address.as_str()),
        ];

        assert_eq!(
            check(&request(&creator, kind, now - REQUEST_WINDOW_SECS, &good)),
            Ok(CheckedRequest {
                group,
                reference: None
            })
        );
        let mut referenced = good.clone();
        referenced.push(("ref", "pending-1"));
        assert_eq!(
            check(&request(&creator, kind, now, &referenced)).map(|c| c.reference),
            Ok(Some("pending-1".into()))
        );

        let mut repeated = good.clone();
        repeated.push(("op", "bind"));
        let mut long = good.clone();
        long.push(("ref", long_ref.as_str()));
        let refused = [
            (kind, now - REQUEST_WINDOW_SECS - 1, good.clone()),
            (kind, now + REQUEST_WINDOW_SECS + 1, good.clone()),
            (24245, now, good.clone()),
            (kind, now, replaced(&good, 0, "retire")),
            (
                kind,
                now,
                replaced(&good, 1, "https://other.example.org/agent-bindings"),
            ),
            (kind, now, replaced(&good, 2, &stranger)),
            (kind, now, replaced(&good, 3, &other_relay)),
            (kind, now, good[..3].to_vec()),
            (kind, now, repeated),
            (kind, now, long),
        ];
        for (kind, created_at, tags) in refused {
            assert!(
                check(&request(&creator, kind, created_at, &tags)).is_err(),
                "{kind} {created_at} {tags:?}"
            );
        }
    }
}
