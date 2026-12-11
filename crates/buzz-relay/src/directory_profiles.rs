//! Optional directory projection. Failures never affect identity or admission.

use crate::{nip_fi_config::CommunitySource, state::AppState};
use buzz_auth::{nip_fi::assertion::ActorClass, VerifiedAssertion};
use buzz_core::{kind::KIND_DIRECTORY_PROFILE, TenantContext};
use buzz_db::{directory_profiles::DirectoryAdmission, Scope};
use std::{collections::BTreeSet, sync::Arc};

/// Start independent directory work only after a successful human admission.
/// An empty issuer/host allowlist starts no work; policy removal uses operator cleanup.
pub(crate) fn admitted(
    state: &Arc<AppState>,
    tenant: &TenantContext,
    assertion: Option<&VerifiedAssertion>,
) -> Option<tokio::task::JoinHandle<()>> {
    if state.config.relay_private_key.is_none() || !state.config.nip_fi.mode.enforces() {
        return None;
    }
    let assertion = assertion.filter(|a| a.actor_class() == ActorClass::Person)?;
    let key = assertion.asserted_key()?;
    let policy = state
        .config
        .nip_fi
        .profile_policies
        .iter()
        .find(|p| p.issuer == assertion.identity().issuer())?;
    // Off means zero tasks, connection acquisitions, transactions or locks.
    if policy.directory_fields_for_host(tenant.host()).is_empty() {
        return None;
    }
    let has_claim = assertion.directory_assertion().is_some();
    let claim = assertion.directory_assertion().cloned().unwrap_or_default();
    if assertion.directory_assertion().is_some() {
        metrics::counter!("buzz_directory_claims_received_total").increment(1);
    }
    for field in &claim.rejected {
        metrics::counter!("buzz_directory_validation_rejected_total", "field" => *field)
            .increment(1);
    }
    let fields = claim
        .fields
        .into_iter()
        .filter(|(name, _)| {
            let allowed = policy
                .directory_fields_for_host(tenant.host())
                .contains(name);
            if !allowed {
                metrics::counter!("buzz_directory_allowlist_drops_total").increment(1);
            }
            allowed
        })
        .collect();
    let enabled = !policy.directory_fields_for_host(tenant.host()).is_empty();
    let state = Arc::clone(state);
    let tenant = tenant.clone();
    let issuer = policy.issuer.clone();
    let issued_at = assertion.issued_at();
    let admitted_at = chrono::Utc::now();
    Some(tokio::spawn(async move {
        let result = state
            .db
            .admit_directory_profile(
                Scope::Home(tenant.community()),
                DirectoryAdmission {
                    issuer: &issuer,
                    pubkey: &key.to_hex(),
                    issued_at,
                    admitted_at,
                    fields: &fields,
                    enabled,
                    membership_required: state.config.require_relay_membership,
                },
                &state.relay_keypair,
                has_claim,
            )
            .await;
        match result {
            Ok(Some(event)) => {
                if crate::verified_profiles::deliver_projection(&state, &tenant, &event).await
                    == "broadcast_failed"
                {
                    metrics::counter!("buzz_directory_broadcast_failed_total").increment(1);
                }
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error,"directory publication failed; next admission retries");
                metrics::counter!("buzz_directory_publication_failed_total").increment(1);
            }
        }
    }))
}

/// Only advertise the allowlist of issuers authorized for this exact host's community.
pub(crate) async fn discovery(
    state: &AppState,
    tenant: &TenantContext,
) -> Option<serde_json::Value> {
    if state.config.relay_private_key.is_none() || !state.config.nip_fi.mode.enforces() {
        return None;
    }
    let mut fields = BTreeSet::new();
    for policy in &state.config.nip_fi.profile_policies {
        let allowed = policy.directory_fields_for_host(tenant.host());
        if allowed.is_empty() {
            continue;
        }
        let authorized = match state.config.nip_fi.source {
            CommunitySource::Env => state
                .config
                .nip_fi
                .communities
                .resolve(tenant.host())
                .is_some_and(|b| b.authorizes(&policy.issuer)),
            CommunitySource::Database => state
                .db
                .lookup_nip_fi_binding_by_host(Scope::Fleet, tenant.host())
                .await
                .ok()
                .flatten()
                .is_some_and(|b| b.active && b.issuers.contains(&policy.issuer)),
        };
        if authorized {
            fields.extend(allowed.iter().cloned());
        }
    }
    (!fields.is_empty()).then(|| serde_json::json!({"kind":KIND_DIRECTORY_PROFILE,"fields":fields}))
}

#[cfg(test)]
pub(crate) mod postgres_tests;
#[cfg(test)]
mod tests;
