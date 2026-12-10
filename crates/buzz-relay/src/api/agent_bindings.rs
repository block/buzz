//! `POST /agent-bindings`: delegate one of an agent's roles to a group, or
//! retire that delegation (NIP-OA, "Delegation").
//!
//! The body carries a kind:24246 request signed by the agent's recorded
//! NIP-OA owner. A bind's NIP-98 proof is signed by the agent key, which
//! proves possession of it; a retire's by the owner, since the agent may
//! already be gone. Either signer is admitted like any community member.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json, Response},
};
use buzz_core::kind::{KIND_AGENT_BINDING_REQUEST, KIND_AGENT_DELEGATION};
use buzz_core::TenantContext;
use buzz_db::agent_binding::{
    group_address, AgentGroupBinding, BindRequest, BindingOutcome, BindingRefusal, BindingRole,
    RetireRequest,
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
/// NIP-98's window because the owner signs the request before the agent's
/// service submits it.
const REQUEST_WINDOW_SECS: u64 = 300;

const MAX_REF_LEN: usize = 256;

#[derive(Deserialize)]
struct BindBody {
    request: Event,
}

/// What a request asks for, after every check that needs no database.
#[derive(Debug, PartialEq, Eq)]
enum Operation {
    Bind { reference: Option<String> },
    Retire { binding_id: Uuid },
}

/// A request that passed every check that needs no database.
#[derive(Debug, PartialEq, Eq)]
struct CheckedRequest {
    agent: PublicKey,
    group: Uuid,
    role: BindingRole,
    operation: Operation,
}

/// Bind or retire the role named by the body's request.
#[allow(clippy::result_large_err)] // Response is the natural error type for axum handlers
pub async fn bind_agent(
    State(state): State<Arc<AppState>>,
    slot: AccessSlot,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<Value>), Response> {
    if !state.config.agent_bindings {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "agent bindings are not enabled on this relay",
        )
        .into_response());
    }
    let (tenant, signer) =
        bridge::authenticate_member_post(&state, &slot, &headers, PATH, &body).await?;
    let bad_request = |reason: String| api_error(StatusCode::BAD_REQUEST, &reason).into_response();
    let BindBody { request } =
        serde_json::from_slice(&body).map_err(|e| bad_request(format!("invalid body: {e}")))?;
    let url = bridge::nip98_expected_url(&state.config.relay_url, &tenant, PATH);
    let endpoint = Endpoint {
        url: &url,
        relay: &state.relay_keypair.public_key(),
        now: nostr::Timestamp::now().as_secs(),
    };
    let checked = check_request(&request, &signer, &endpoint).map_err(bad_request)?;
    let outcome = apply(&state, &tenant, &request, &checked)
        .await
        .map_err(|e| internal_error(&format!("agent binding: {e}")).into_response())?;
    answer(&state, &tenant, outcome, &checked.operation)
        .await
        .map_err(IntoResponse::into_response)
}

async fn apply(
    state: &AppState,
    tenant: &TenantContext,
    request: &Event,
    checked: &CheckedRequest,
) -> buzz_db::Result<BindingOutcome> {
    let scope = buzz_db::Scope::Home(tenant.community());
    let agent = checked.agent.to_bytes();
    let signer = request.pubkey.to_bytes();
    match &checked.operation {
        Operation::Bind { reference } => {
            let bind = BindRequest {
                agent_pubkey: &agent,
                role: checked.role,
                group_channel_id: checked.group,
                creator_pubkey: &signer,
                request_event_id: request.id.as_bytes(),
                reference: reference.as_deref(),
            };
            state
                .db
                .bind_agent_to_group(scope, bind, &state.relay_keypair)
                .await
        }
        Operation::Retire { binding_id } => {
            let retire = RetireRequest {
                agent_pubkey: &agent,
                role: checked.role,
                group_channel_id: checked.group,
                binding_id: *binding_id,
                owner_pubkey: &signer,
            };
            state
                .db
                .retire_agent_binding(scope, retire, &state.relay_keypair)
                .await
        }
    }
}

/// Answer a refusal with its status, or the binding after fanning out a new
/// receipt: 201 for a new binding, 200 otherwise.
async fn answer(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    outcome: BindingOutcome,
    operation: &Operation,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    let (binding, receipt, changed) = match outcome {
        BindingOutcome::Refused(refusal) => {
            return Err(api_error(refusal_status(refusal), refusal.code()))
        }
        BindingOutcome::Applied {
            binding,
            receipt,
            changed,
        } => (binding, receipt, changed),
    };
    if changed {
        crate::handlers::event::dispatch_persistent_event(
            tenant,
            state,
            &receipt,
            KIND_AGENT_DELEGATION,
            &state.relay_keypair.public_key().to_hex(),
            None,
        )
        .await;
    }
    let created = changed && matches!(operation, Operation::Bind { .. });
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let body = json!({ "binding": binding_json(&binding), "event": receipt.event });
    Ok((status, Json(body)))
}

/// Check a kind:24246 request against the NIP-98 signer that submitted it to
/// `url`: the agent for a bind, the request's own signer for a retire.
/// Where and when a request is checked: this endpoint's URL, the relay whose
/// groups it may name, and the relay's clock.
struct Endpoint<'a> {
    url: &'a str,
    relay: &'a PublicKey,
    now: u64,
}

fn check_request(
    request: &Event,
    signer: &PublicKey,
    endpoint: &Endpoint<'_>,
) -> Result<CheckedRequest, String> {
    if request.kind.as_u16() as u32 != KIND_AGENT_BINDING_REQUEST {
        return Err("request must be kind 24246".into());
    }
    request
        .verify()
        .map_err(|_| "request signature is invalid".to_string())?;
    if request.created_at.as_secs().abs_diff(endpoint.now) > REQUEST_WINDOW_SECS {
        return Err("request created_at is outside the allowed window".into());
    }
    if single_tag(request, "u")? != Some(endpoint.url) {
        return Err("request u tag must name this endpoint".into());
    }
    let agent = single_tag(request, "p")?
        .and_then(|p| PublicKey::from_hex(p).ok())
        .ok_or("request p tag must name the agent key")?;
    let address = single_tag(request, "a")?.ok_or("request needs an a tag")?;
    let group = address
        .rsplit_once(':')
        .and_then(|(_, id)| Uuid::parse_str(id).ok())
        .filter(|group| group_address(endpoint.relay, *group) == address)
        .ok_or("request a tag must name a group on this relay")?;
    let role = single_tag(request, "role")?
        .and_then(BindingRole::parse)
        .ok_or("request role must be admin or use")?;
    let operation = match single_tag(request, "op")? {
        Some("bind") if *signer == agent => Operation::Bind {
            reference: reference(request)?,
        },
        Some("bind") => return Err("a bind's HTTP request must be signed by the agent key".into()),
        Some("retire") if *signer == request.pubkey => Operation::Retire {
            binding_id: single_tag(request, "binding")?
                .and_then(|id| Uuid::parse_str(id).ok())
                .ok_or("a retire needs a binding tag naming the binding id")?,
        },
        Some("retire") => {
            return Err("a retire's HTTP request must be signed by the request's signer".into())
        }
        _ => return Err("request op must be bind or retire".into()),
    };
    Ok(CheckedRequest {
        agent,
        group,
        role,
        operation,
    })
}

fn reference(request: &Event) -> Result<Option<String>, String> {
    let reference = single_tag(request, "ref")?;
    if reference.is_some_and(|r| r.is_empty() || r.len() > MAX_REF_LEN) {
        return Err(format!("request ref must be 1 to {MAX_REF_LEN} bytes"));
    }
    Ok(reference.map(str::to_owned))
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

fn refusal_status(refusal: BindingRefusal) -> StatusCode {
    match refusal {
        BindingRefusal::NotAgentOwner | BindingRefusal::GroupUnavailable => StatusCode::FORBIDDEN,
        BindingRefusal::BindingConflict => StatusCode::CONFLICT,
        BindingRefusal::BindingNotFound => StatusCode::NOT_FOUND,
    }
}

fn binding_json(binding: &AgentGroupBinding) -> Value {
    json!({
        "agent": hex::encode(&binding.agent_pubkey),
        "role": binding.role.as_str(),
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

    const NOW: u64 = 1_000_000;
    const KIND: u16 = KIND_AGENT_BINDING_REQUEST as u16;

    /// An owner, its agent, and a group on the relay.
    struct Fixture {
        owner: Keys,
        agent: Keys,
        relay: Keys,
        group: Uuid,
        agent_hex: String,
        address: String,
    }

    impl Fixture {
        fn new() -> Self {
            let (agent, relay, group) = (Keys::generate(), Keys::generate(), Uuid::new_v4());
            Self {
                owner: Keys::generate(),
                agent_hex: agent.public_key().to_hex(),
                address: group_address(&relay.public_key(), group),
                agent,
                relay,
                group,
            }
        }

        /// A well-formed request's tags for `op`, without its optional tags.
        fn tags(&self, op: &'static str) -> Vec<(&str, &str)> {
            vec![
                ("op", op),
                ("u", URL),
                ("p", self.agent_hex.as_str()),
                ("a", self.address.as_str()),
                ("role", "admin"),
            ]
        }

        /// The owner's kind:24246 request with `tags`, signed at `created_at`.
        fn signed(&self, created_at: u64, tags: &[(&str, &str)]) -> Event {
            request(&self.owner, KIND, created_at, tags)
        }

        /// Checks `event` as proven by `signer`.
        fn check(&self, event: &Event, signer: &Keys) -> Result<CheckedRequest, String> {
            let endpoint = Endpoint {
                url: URL,
                relay: &self.relay.public_key(),
                now: NOW,
            };
            check_request(event, &signer.public_key(), &endpoint)
        }
    }

    /// A bind proven by the agent names the agent, role and group, with an
    /// optional reference, within the request window.
    /// Mutation: take the role or reference from the wrong tag, or narrow the
    /// window → RED.
    #[test]
    fn a_bind_names_the_agent_role_and_group() {
        let f = Fixture::new();
        let good = f.tags("bind");
        assert_eq!(
            f.check(&f.signed(NOW - REQUEST_WINDOW_SECS, &good), &f.agent),
            Ok(CheckedRequest {
                agent: f.agent.public_key(),
                group: f.group,
                role: BindingRole::Admin,
                operation: Operation::Bind { reference: None },
            })
        );
        let mut referenced = replaced(&good, 4, "use");
        referenced.push(("ref", "pending-1"));
        assert_eq!(
            f.check(&f.signed(NOW, &referenced), &f.agent)
                .map(|c| (c.role, c.operation)),
            Ok((
                BindingRole::Use,
                Operation::Bind {
                    reference: Some("pending-1".into())
                }
            ))
        );
        assert!(
            f.check(&f.signed(NOW, &good), &f.owner).is_err(),
            "a bind proven by another key"
        );
    }

    /// Mutation: drop any one check in `check_request` → RED.
    #[test]
    fn a_request_must_name_this_endpoint_agent_role_and_relay_group() {
        let f = Fixture::new();
        let good = f.tags("bind");
        let other_relay = group_address(&Keys::generate().public_key(), f.group);
        let long_ref = "x".repeat(MAX_REF_LEN + 1);
        let mut repeated = good.clone();
        repeated.push(("role", "admin"));
        let mut long = good.clone();
        long.push(("ref", long_ref.as_str()));
        let refused = [
            (KIND, NOW - REQUEST_WINDOW_SECS - 1, good.clone()),
            (KIND, NOW + REQUEST_WINDOW_SECS + 1, good.clone()),
            (24245, NOW, good.clone()),
            (KIND, NOW, replaced(&good, 0, "unbind")),
            (
                KIND,
                NOW,
                replaced(&good, 1, "https://other.example.org/agent-bindings"),
            ),
            (KIND, NOW, replaced(&good, 2, "not-a-key")),
            (KIND, NOW, replaced(&good, 3, &other_relay)),
            (KIND, NOW, replaced(&good, 4, "owner")),
            (KIND, NOW, good[..4].to_vec()),
            (KIND, NOW, repeated),
            (KIND, NOW, long),
        ];
        for (kind, created_at, tags) in refused {
            assert!(
                f.check(&request(&f.owner, kind, created_at, &tags), &f.agent)
                    .is_err(),
                "{kind} {created_at} {tags:?}"
            );
        }
    }

    /// A retire is proven by the request's own signer and names a binding id.
    /// Mutation: drop the retire signer check or the binding tag → RED.
    #[test]
    fn a_retire_is_proven_by_its_signer_and_names_a_binding() {
        let f = Fixture::new();
        let binding_id = Uuid::new_v4();
        let binding_hex = binding_id.to_string();
        let mut good = f.tags("retire");
        good.push(("binding", binding_hex.as_str()));

        assert_eq!(
            f.check(&f.signed(NOW, &good), &f.owner)
                .map(|c| c.operation),
            Ok(Operation::Retire { binding_id })
        );
        assert!(
            f.check(&f.signed(NOW, &good), &f.agent).is_err(),
            "proven by the agent"
        );
        assert!(
            f.check(&f.signed(NOW, &good[..5]), &f.owner).is_err(),
            "no binding tag"
        );
        assert!(
            f.check(&f.signed(NOW, &replaced(&good, 5, "7")), &f.owner)
                .is_err(),
            "bad binding id"
        );
    }
}
