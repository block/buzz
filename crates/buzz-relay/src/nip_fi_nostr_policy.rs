//! Operator trust for the NIP-FI Nostr issuer, resolved after tenant binding.

use std::collections::{BTreeMap, BTreeSet};

use axum::http::{header, HeaderMap, StatusCode};
use buzz_auth::{nip_fi::provision::canonical_authority, DenialClass};
use buzz_core::{CommunityId, TenantContext};
use nostr::PublicKey;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::config::ConfigError;
use crate::settings::{registry::EnvSnapshot, NIP_FI_NOSTR_POLICY};
use crate::state::AppState;

/// Keys trusted by one community's Nostr issuer.
#[derive(Clone, Debug, Deserialize)]
#[serde(transparent)]
pub struct NostrKeyScope(#[serde(deserialize_with = "parse_keys")] BTreeSet<PublicKey>);

impl NostrKeyScope {
    /// Public keys on this community's allowlist.
    pub fn keys(&self) -> impl Iterator<Item = PublicKey> + '_ {
        self.0.iter().copied()
    }

    /// Whether the key may assert its own identity or vouch for an agent.
    pub fn trusts(&self, key: &PublicKey) -> bool {
        self.0.contains(key)
    }
}

fn parse_keys<'de, D: Deserializer<'de>>(de: D) -> Result<BTreeSet<PublicKey>, D::Error> {
    Vec::<String>::deserialize(de)?
        .iter()
        .enumerate()
        .map(|(index, key)| {
            PublicKey::from_hex(key)
                .and_then(|key| key.xonly().map(|_| key))
                .map_err(|_| {
                    de::Error::custom(format!("invalid Nostr public key at index {index}"))
                })
        })
        .collect()
}

/// Operator policy for independently configured community allowlists.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(try_from = "ConfiguredPolicy")]
pub struct NostrIssuerPolicy {
    version: Option<i64>,
    communities: BTreeMap<String, NostrKeyScope>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfiguredPolicy {
    version: i64,
    #[serde(deserialize_with = "parse_communities")]
    communities: BTreeMap<String, NostrKeyScope>,
}

impl TryFrom<ConfiguredPolicy> for NostrIssuerPolicy {
    type Error = &'static str;

    fn try_from(document: ConfiguredPolicy) -> Result<Self, Self::Error> {
        if document.version <= 0 {
            return Err("version must be a positive signed 64-bit integer");
        }
        Ok(Self {
            version: Some(document.version),
            communities: document.communities,
        })
    }
}

/// The canonical audience and allowlist for the bound community.
pub struct ResolvedNostrPolicy<'a> {
    /// The community selected by the host binding.
    pub community: CommunityId,
    /// The exact audience the signed assertion must carry.
    pub audience: String,
    /// The community's effective allowlist.
    pub scope: &'a NostrKeyScope,
}

impl NostrIssuerPolicy {
    pub(crate) fn from_snapshot(env: &EnvSnapshot) -> Result<Self, ConfigError> {
        let raw = match env
            .get(&NIP_FI_NOSTR_POLICY)
            .map_err(ConfigError::InvalidValue)?
        {
            Ok(raw) if !raw.trim().is_empty() => raw,
            Ok(_) | Err(std::env::VarError::NotPresent) => return Ok(Self::default()),
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(ConfigError::InvalidValue(
                    "BUZZ_NIP_FI_NOSTR_POLICY must be valid UTF-8".to_owned(),
                ));
            }
        };
        if !raw.trim_start().starts_with('{') {
            return Err(ConfigError::InvalidValue(
                "BUZZ_NIP_FI_NOSTR_POLICY must be a JSON object".to_owned(),
            ));
        }
        serde_json::from_str(&raw).map_err(|err| {
            ConfigError::InvalidValue(format!(
                "BUZZ_NIP_FI_NOSTR_POLICY has an invalid policy at line {} column {}; expected a positive version and canonical HTTPS community URIs mapped to hex Nostr public keys",
                err.line(),
                err.column()
            ))
        })
    }

    /// Configured grant version. None leaves shared policy untouched.
    pub fn version(&self) -> Option<i64> {
        self.version
    }

    /// Explicit allowlists to reconcile at the configured version.
    pub fn communities(&self) -> impl Iterator<Item = (&str, &NostrKeyScope)> {
        self.communities
            .iter()
            .map(|(uri, scope)| (uri.as_str(), scope))
    }

    /// Resolve policy for a tenant the server has already bound to the request.
    /// The JWT issuer registry is independent of this lookup. Newly created
    /// communities use the same host binding and policy as existing ones.
    pub fn resolve(&self, tenant: &TenantContext) -> Option<ResolvedNostrPolicy<'_>> {
        if self.communities.is_empty() {
            return None;
        }
        let audience = format!("https://{}", tenant.host());
        let scope = self.resolve_audience(&audience)?;
        Some(ResolvedNostrPolicy {
            community: tenant.community(),
            audience,
            scope,
        })
    }

    /// Resolve an audience the server established through community binding.
    pub fn resolve_audience(&self, audience: &str) -> Option<&NostrKeyScope> {
        self.communities
            .get(audience)
            .filter(|scope| !scope.0.is_empty())
    }
}

/// Resolve the virtual issuer against the authoritative request host binding.
/// A missing host row has no policy. A failed lookup gives no admission proof.
pub async fn resolve_request<'a>(
    state: &'a AppState,
    headers: &HeaderMap,
) -> Result<Option<ResolvedNostrPolicy<'a>>, DenialClass> {
    let config = &state.config.nip_fi_nostr_policy;
    if config.communities.is_empty() {
        return Ok(None);
    }
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    match crate::nip_fi_policy::resolve(state, headers).await {
        Ok(binding) => Ok(binding
            .tenant(host)
            .and_then(|tenant| config.resolve(&tenant))),
        Err(response) if response.status() == StatusCode::NOT_FOUND => Ok(None),
        Err(_) => Err(DenialClass::AuthorizationUnavailable),
    }
}

fn parse_communities<'de, D: Deserializer<'de>>(
    de: D,
) -> Result<BTreeMap<String, NostrKeyScope>, D::Error> {
    struct CommunityScopes;

    impl<'de> Visitor<'de> for CommunityScopes {
        type Value = BTreeMap<String, NostrKeyScope>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map from canonical community URIs to Nostr key scopes")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut scopes = BTreeMap::new();
            while let Some((uri, scope)) = map.next_entry::<String, NostrKeyScope>()? {
                if canonical_authority(&uri).is_none() {
                    return Err(de::Error::custom("invalid canonical community URI"));
                }
                if scopes.insert(uri, scope).is_some() {
                    return Err(de::Error::custom("duplicate canonical community URI"));
                }
            }
            Ok(scopes)
        }
    }

    de.deserialize_map(CommunityScopes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::nip_fi_policy::{OpenPolicy, PolicySource};
    use crate::settings::RELAY_SETTINGS;
    use crate::tenant::{bind_community, HostResolver};
    use buzz_db::community_auth::CommunityAuthPolicy;
    use futures_util::future::{BoxFuture, FutureExt};
    use std::sync::Arc;

    const ENV: &str = "BUZZ_NIP_FI_NOSTR_POLICY";
    const CLIENT: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
    const OWNER: &str = "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";

    fn startup(raw: Option<&str>) -> Result<Config, ConfigError> {
        let env = EnvSnapshot::from_pairs(&RELAY_SETTINGS, raw.map(|raw| (ENV, raw))).unwrap();
        Config::from_snapshot(&env)
    }

    #[derive(Default)]
    struct Tenants(BTreeMap<&'static str, CommunityId>);

    impl HostResolver for Tenants {
        type Error = std::convert::Infallible;

        async fn resolve_host(&self, host: &str) -> Result<Option<CommunityId>, Self::Error> {
            Ok(self.0.get(host).copied())
        }
    }

    #[tokio::test]
    async fn configured_policy_follows_host_binding_for_existing_and_new_tenants() {
        let raw = serde_json::json!({
            "version": 1,
            "communities": {
                "https://isolated.example.org": [OWNER],
                "https://disabled.example.org": [],
                "https://new.example.org:8443": [CLIENT]
            }
        });
        let config = startup(Some(&raw.to_string())).unwrap();
        let policy = &config.nip_fi_nostr_policy;
        let client = PublicKey::from_hex(CLIENT).unwrap();
        let owner = PublicKey::from_hex(OWNER).unwrap();
        let mut tenants = Tenants::default();
        tenants.0.insert(
            "isolated.example.org",
            CommunityId::from_uuid(uuid::Uuid::from_u128(1)),
        );
        tenants.0.insert(
            "disabled.example.org",
            CommunityId::from_uuid(uuid::Uuid::from_u128(2)),
        );

        let isolated = bind_community(&tenants, "Isolated.Example.org.:443")
            .await
            .unwrap();
        let resolved = policy.resolve(&isolated).unwrap();
        assert_eq!(resolved.audience, "https://isolated.example.org");
        assert!(resolved.scope.trusts(&owner));
        assert!(!resolved.scope.trusts(&client));

        let disabled = bind_community(&tenants, "disabled.example.org")
            .await
            .unwrap();
        assert!(policy.resolve(&disabled).is_none());

        assert!(bind_community(&tenants, "new.example.org:8443")
            .await
            .is_err());
        tenants.0.insert(
            "new.example.org:8443",
            CommunityId::from_uuid(uuid::Uuid::from_u128(3)),
        );
        let newly_bound = bind_community(&tenants, "NEW.example.org:8443")
            .await
            .unwrap();
        let resolved = policy.resolve(&newly_bound).unwrap();
        assert_eq!(resolved.audience, "https://new.example.org:8443");
        assert!(resolved.scope.trusts(&client));
        assert!(!resolved.scope.trusts(&owner));
    }

    #[tokio::test]
    async fn absent_policy_and_unlisted_community_are_off() {
        let tenants = Tenants(BTreeMap::from([(
            "unlisted.example.org",
            CommunityId::from_uuid(uuid::Uuid::from_u128(1)),
        )]));
        let tenant = bind_community(&tenants, "unlisted.example.org")
            .await
            .unwrap();
        let per_community = format!(
            r#"{{"version":1,"communities":{{"https://listed.example.org":["{CLIENT}"]}}}}"#
        );

        for (raw, version) in [
            (None, None),
            (Some(""), None),
            (Some(r#"{"version":2,"communities":{}}"#), Some(2)),
            (Some(per_community.as_str()), Some(1)),
        ] {
            let config = startup(raw).unwrap();
            assert_eq!(config.nip_fi_nostr_policy.version(), version);
            assert!(config.nip_fi_nostr_policy.resolve(&tenant).is_none());
        }
    }

    #[tokio::test]
    async fn configured_uri_requires_successful_request_host_binding() {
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
        let raw = serde_json::json!({
            "version": 1,
            "communities": { "https://new.example.org": [CLIENT] }
        });
        Arc::make_mut(&mut state.config).nip_fi_nostr_policy =
            startup(Some(&raw.to_string())).unwrap().nip_fi_nostr_policy;
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "NEW.example.org.:443".parse().unwrap());

        state.nip_fi_policy = Arc::new(HostMiss);
        assert!(resolve_request(&state, &headers).await.unwrap().is_none());
        state.nip_fi_policy = Arc::new(LookupUnavailable);
        assert!(matches!(
            resolve_request(&state, &headers).await,
            Err(DenialClass::AuthorizationUnavailable)
        ));
        let id = uuid::Uuid::from_u128(123);
        state.nip_fi_policy = Arc::new(OpenPolicy(id));
        let resolved = resolve_request(&state, &headers).await.unwrap().unwrap();
        assert_eq!(resolved.community.as_uuid(), &id);
        assert_eq!(resolved.audience, "https://new.example.org");
        assert!(resolved.scope.trusts(&PublicKey::from_hex(CLIENT).unwrap()));
    }

    #[test]
    fn malformed_policy_refuses_startup_without_logging_config_values() {
        for raw in [
            r#"[]"#,
            r#"{"version":1,"relay_wide":[],"communities":{}}"#,
            r#"{}"#,
            r#"{"communities":{}}"#,
            r#"{"version":1}"#,
            r#"{"version":0,"communities":{}}"#,
            r#"{"version":-1,"communities":{}}"#,
            r#"{"version":9223372036854775808,"communities":{}}"#,
            r#"{"version":1,"communities":{"https://example.org":["private-value"]}}"#,
            r#"{"version":1,"communities":{"https://example.org":["ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"]}}"#,
            r#"{"version":1,"communities":{"https://example.org":{"clients":["private-value"]}}}"#,
            r#"{"version":1,"communities":{"https://private-value.example.org:443":[]}}"#,
            r#"{"version":1,"communities":{"https://private-value.example.org/":[]}}"#,
            r#"{"version":1,"communities":{"https://private-value.example.org":[],"https://private-value.example.org":[]}}"#,
        ] {
            let err = startup(Some(raw)).unwrap_err().to_string();
            assert!(err.contains(ENV), "{err}");
            assert!(!err.contains("private-value"), "{err}");
        }
    }
}
