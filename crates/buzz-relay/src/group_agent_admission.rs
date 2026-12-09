use std::future::Future;

use buzz_auth::{DenialClass, VerifiedAssertion};
use buzz_core::CommunityId;
use buzz_db::Scope;
use nostr::PublicKey;

use crate::state::AppState;

pub(crate) const REFUSAL: &str = "restricted: group-owned agent admission refused";

/// Enforce the local binding after proof of the Nostr key. Bound keys stay
/// restricted even when the pilot is off or the relay accepts legacy proofs.
pub(crate) async fn authorize(
    state: &AppState,
    community: impl Future<Output = Result<CommunityId, DenialClass>>,
    pubkey: PublicKey,
    assertion: Option<&VerifiedAssertion>,
) -> Result<(), DenialClass> {
    let workload = assertion.filter(|assertion| assertion.is_client_subject());
    if !state.config.agent_binding_protection {
        return workload
            .is_none()
            .then_some(())
            .ok_or(DenialClass::AuthorizationDenied);
    }
    let community = community.await?;
    let binding = tokio::time::timeout(
        crate::nip_fi_policy::POLICY_READ_BUDGET,
        state
            .db
            .group_agent_admission(Scope::Home(community), pubkey.as_bytes()),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .ok_or(DenialClass::AuthorizationUnavailable)?;

    match (binding, workload) {
        (None, None) => Ok(()),
        (Some(binding), Some(assertion)) if state.config.group_agent_admission => {
            authorize_workload(&binding, assertion, pubkey)
        }
        _ => Err(DenialClass::AuthorizationDenied),
    }
}

fn authorize_workload(
    binding: &buzz_db::agent_binding::AgentBindingAdmission,
    assertion: &VerifiedAssertion,
    pubkey: PublicKey,
) -> Result<(), DenialClass> {
    if !binding.is_active() {
        return Err(DenialClass::AuthorizationDenied);
    }
    if assertion.owner().is_some() || assertion.asserted_key() != Some(pubkey) {
        return Err(DenialClass::AuthorizationDenied);
    }
    let subject = assertion.identity().subject();
    if binding
        .workload_subject
        .as_deref()
        .is_some_and(|pin| pin != subject)
    {
        return Err(DenialClass::AuthorizationDenied);
    }
    if !is_workload_spiffe_id(subject) {
        return Err(DenialClass::AuthorizationDenied);
    }
    Ok(())
}

fn is_workload_spiffe_id(subject: &str) -> bool {
    let Some((trust_domain, workload)) = subject
        .strip_prefix("spiffe://")
        .and_then(|id| id.split_once('/'))
    else {
        return false;
    };
    let valid_domain = !trust_domain.is_empty()
        && trust_domain
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b".-_".contains(&c));
    valid_domain && workload.split('/').all(valid_workload_segment)
}

fn valid_workload_segment(segment: &str) -> bool {
    !matches!(segment, "" | "." | "..")
        && segment
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-_~".contains(&c))
}

/// Group agents cannot derive channel rights from open visibility.
pub(crate) async fn requires_explicit_membership(
    state: &AppState,
    community: CommunityId,
    pubkey: &[u8],
) -> buzz_db::Result<bool> {
    if !state.config.group_agent_admission {
        return Ok(false);
    }
    Ok(state
        .db
        .group_agent_admission(Scope::Home(community), pubkey)
        .await?
        .is_some())
}
