//! Operator trust for the NIP-FI Nostr issuer, resolved after tenant binding.

use std::collections::{BTreeMap, BTreeSet};

use buzz_auth::nip_fi::provision::canonical_authority;
use buzz_core::TenantContext;
use nostr::PublicKey;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::config::ConfigError;
use crate::settings::{registry::EnvSnapshot, NIP_FI_NOSTR_POLICY};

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
#[serde(default, deny_unknown_fields)]
pub struct NostrIssuerPolicy {
    #[serde(deserialize_with = "parse_communities")]
    communities: BTreeMap<String, NostrKeyScope>,
}

/// The canonical audience and allowlist for the bound community.
pub struct ResolvedNostrPolicy<'a> {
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
                "BUZZ_NIP_FI_NOSTR_POLICY has an invalid policy at line {} column {}; expected canonical HTTPS community URIs and hex Nostr public keys",
                err.line(),
                err.column()
            ))
        })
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
        Some(ResolvedNostrPolicy { audience, scope })
    }

    /// Resolve an audience the server established through community binding.
    pub fn resolve_audience(&self, audience: &str) -> Option<&NostrKeyScope> {
        self.communities
            .get(audience)
            .filter(|scope| !scope.0.is_empty())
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
    use crate::settings::RELAY_SETTINGS;
    use crate::tenant::{bind_community, HostResolver};
    use buzz_core::tenant::CommunityId;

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
        let per_community =
            format!(r#"{{"communities":{{"https://listed.example.org":["{CLIENT}"]}}}}"#);

        for raw in [None, Some(""), Some("{}"), Some(per_community.as_str())] {
            let config = startup(raw).unwrap();
            assert!(config.nip_fi_nostr_policy.resolve(&tenant).is_none());
        }
    }

    #[test]
    fn malformed_policy_refuses_startup_without_logging_config_values() {
        for raw in [
            r#"[]"#,
            r#"{"relay_wide":[]}"#,
            r#"{"communities":{"https://example.org":["private-value"]}}"#,
            r#"{"communities":{"https://example.org":["ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"]}}"#,
            r#"{"communities":{"https://example.org":{"clients":["private-value"]}}}"#,
            r#"{"communities":{"https://private-value.example.org:443":[]}}"#,
            r#"{"communities":{"https://private-value.example.org/":[]}}"#,
            r#"{"communities":{"https://private-value.example.org":[],"https://private-value.example.org":[]}}"#,
        ] {
            let err = startup(Some(raw)).unwrap_err().to_string();
            assert!(err.contains(ENV), "{err}");
            assert!(!err.contains("private-value"), "{err}");
        }
    }
}
