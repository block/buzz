//! Host binding for community-managed NIP-FI Nostr allowlists.

use axum::http::{header, HeaderMap, StatusCode};
use buzz_auth::{nip_fi::provision::canonical_authority, DenialClass};
use buzz_core::{CommunityId, TenantContext};

use crate::state::AppState;

/// The host-bound identity used to read a community's Nostr allowlist.
pub struct ResolvedNostrPolicy {
    /// Community selected by the host binding.
    pub community: CommunityId,
    /// Exact audience a signed assertion or management command must carry.
    pub audience: String,
}

/// Derive an exact canonical NIP-FI audience from the bound tenant.
pub(crate) fn audience(tenant: &TenantContext) -> Option<String> {
    let audience = format!("https://{}", tenant.host());
    canonical_authority(&audience).map(|_| ())?;
    Some(audience)
}

/// Resolve the virtual issuer only for a host-bound community whose
/// operator-controlled switch is on. Lookup failures remain unavailable.
pub async fn resolve_request(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<ResolvedNostrPolicy>, DenialClass> {
    let Some(tenant) = resolve_bound(state, headers).await? else {
        return Ok(None);
    };
    let Some(audience) = audience(&tenant) else {
        return Ok(None);
    };
    let enabled = state
        .db
        .nip_fi_allowlist_enabled(buzz_db::Scope::Home(tenant.community()), tenant.host())
        .await
        .map_err(|_| DenialClass::AuthorizationUnavailable)?;
    Ok((enabled == Some(true)).then_some(ResolvedNostrPolicy {
        community: tenant.community(),
        audience,
    }))
}

async fn resolve_bound(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<TenantContext>, DenialClass> {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    match crate::nip_fi_policy::resolve(state, headers).await {
        Ok(binding) => Ok(binding.tenant(host)),
        Err(response) if response.status() == StatusCode::NOT_FOUND => Ok(None),
        Err(_) => Err(DenialClass::AuthorizationUnavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nip_fi_policy::{OpenPolicy, PolicySource};
    use buzz_db::community_auth::CommunityAuthPolicy;
    use futures_util::future::{BoxFuture, FutureExt};
    use std::sync::Arc;

    #[tokio::test]
    async fn virtual_audience_requires_successful_request_host_binding() {
        struct HostMiss;
        impl PolicySource for HostMiss {
            fn lookup<'a>(
                &'a self,
                _: &'a str,
            ) -> BoxFuture<'a, Result<Option<CommunityAuthPolicy>, ()>> {
                async { Ok(None) }.boxed()
            }
        }

        struct LookupUnavailable;
        impl PolicySource for LookupUnavailable {
            fn lookup<'a>(
                &'a self,
                _: &'a str,
            ) -> BoxFuture<'a, Result<Option<CommunityAuthPolicy>, ()>> {
                async { Err(()) }.boxed()
            }
        }

        let base = crate::state::tests::test_state_with_unreachable_database_url(
            "postgres://127.0.0.1:1/none",
        )
        .await;
        let mut state = (*base).clone();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "NEW.example.org.:443".parse().unwrap());

        state.nip_fi_policy = Arc::new(HostMiss);
        assert!(resolve_bound(&state, &headers).await.unwrap().is_none());
        state.nip_fi_policy = Arc::new(LookupUnavailable);
        assert!(matches!(
            resolve_bound(&state, &headers).await,
            Err(DenialClass::AuthorizationUnavailable)
        ));
        let id = uuid::Uuid::from_u128(123);
        state.nip_fi_policy = Arc::new(OpenPolicy(id));
        let resolved = resolve_bound(&state, &headers).await.unwrap().unwrap();
        assert_eq!(resolved.community().as_uuid(), &id);
        assert_eq!(
            audience(&resolved).as_deref(),
            Some("https://new.example.org")
        );
    }
}
