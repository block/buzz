//! The headless Git signer. The trusted launcher holds the agent key and
//! the issuer grant; the Git process receives only the carrier's handle.
//! The issuer grant establishes identity. Repo access comes from the relay's
//! repository grant and the same authority checks used for other Git callers.

use base64::{engine::general_purpose::STANDARD, engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use nostr::{JsonUtil, Keys, PublicKey};
use reqwest::header::HeaderValue;
use serde::Deserialize;

use crate::client::sensitive;
use crate::error::CliError;
use crate::federated_identity::{
    canonical_relay_url, nip98_event, AdapterSession, FEDERATED_IDENTITY_ADAPTER_ENV,
};

const AGENT_ASSERTION_PATH: &str = "/v1/nip-fi/agent-assertion";
const GRANT_ENV: &str = "BUZZ_FEDERATED_IDENTITY_AGENT_GRANT";
const OWNER_ENV: &str = "BUZZ_FEDERATED_IDENTITY_AGENT_OWNER";
const ISSUER_ENV: &str = "BUZZ_FEDERATED_IDENTITY_AGENT_ISSUER";
const KEY_ENV: &str = "BUZZ_PRIVATE_KEY";

/// Agent enrollment settings to remove before launching any Git subprocess.
pub(crate) const ENROLLMENT_ENV: &[&str] = &[GRANT_ENV, OWNER_ENV, ISSUER_ENV];

/// An enrolled CI agent bound to the tenant selected by this Git invocation.
pub(crate) struct CiGitSigner {
    keys: Keys,
    assertion: AdapterSession,
    owner: String,
    issuer: String,
    audience: String,
}

impl CiGitSigner {
    /// An enrolled grant selects CI explicitly. Partial enrollment settings
    /// fail closed instead of falling through to a different identity.
    pub(crate) fn from_env(repo_url: &str) -> Result<Option<Self>, CliError> {
        if !ENROLLMENT_ENV
            .iter()
            .any(|name| std::env::var_os(name).is_some())
        {
            return Ok(None);
        }
        let required = |name| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| CliError::Auth(format!("CI Git requires {name}")))
        };
        let keys = Keys::parse(&required(KEY_ENV)?)
            .map_err(|_| CliError::Auth(format!("invalid CI agent key in {KEY_ENV}")))?;
        let owner = PublicKey::from_hex(&required(OWNER_ENV)?)
            .map_err(|_| CliError::Auth(format!("invalid owner key in {OWNER_ENV}")))?;
        Self::new(
            keys,
            &required(FEDERATED_IDENTITY_ADAPTER_ENV)?,
            &required(GRANT_ENV)?,
            owner,
            &required(ISSUER_ENV)?,
            repo_url,
        )
        .map(Some)
    }

    fn new(
        keys: Keys,
        adapter: &str,
        grant: &str,
        owner: PublicKey,
        issuer: &str,
        repo_url: &str,
    ) -> Result<Self, CliError> {
        if owner == keys.public_key() || issuer.is_empty() {
            return Err(CliError::Auth(
                "CI Git needs the distinct owner key and issuer from the agent enrollment".into(),
            ));
        }
        let relay = canonical_relay_url(repo_url)?;
        let audience = relay.replacen("wss://", "https://", 1);
        Ok(Self {
            assertion: AdapterSession::for_endpoint(adapter, grant, &relay, AGENT_ASSERTION_PATH)?,
            keys,
            owner: owner.to_hex(),
            issuer: issuer.to_owned(),
            audience,
        })
    }

    /// Sign one request after the carrier has checked its repo and service.
    pub(crate) async fn authorize(&self, method: &str, url: &str) -> Result<GitProof, CliError> {
        let agent = self.keys.public_key().to_hex();
        let assertion = self
            .assertion
            .assertion_validated(&self.keys, |token| {
                validate_agent_assertion(token, &agent, &self.owner, &self.issuer, &self.audience)
            })
            .await?
            .ok_or_else(|| CliError::Auth("the CI agent issuer returned no assertion".into()))?;
        let proof = nip98_event(method, url, None)?
            .sign_with_keys(&self.keys)
            .map_err(|_| CliError::Auth("the CI agent could not sign the Git request".into()))?;
        Ok(GitProof {
            event_id: proof.id.to_hex(),
            authorization: sensitive(format!("Nostr {}", STANDARD.encode(proof.as_json())))?,
            federated_identity: sensitive(format!("Bearer {assertion}"))?,
        })
    }
}

/// The carrier's two HTTP headers and the public ID for a trace receipt.
pub(crate) struct GitProof {
    pub(crate) event_id: String,
    pub(crate) authorization: HeaderValue,
    pub(crate) federated_identity: HeaderValue,
}

#[derive(Deserialize)]
struct ProtectedHeader {
    typ: String,
}

#[derive(Deserialize)]
struct AgentClaims {
    nostr_pubkey: String,
    nostr_owner_pubkey: String,
    iss: String,
    aud: String,
}

/// The common mint path checks the response key, compact JWS and expiry.
/// The relay verifies the signature. Check what this enrollment expects
/// before attaching or caching the assertion.
fn validate_agent_assertion(
    token: &str,
    agent: &str,
    owner: &str,
    issuer: &str,
    audience: &str,
) -> Result<(), CliError> {
    let invalid = || CliError::Auth("the CI agent issuer returned an invalid assertion".into());
    let (header, rest) = token.split_once('.').ok_or_else(invalid)?;
    let (claims, _) = rest.split_once('.').ok_or_else(invalid)?;
    let decode = |part| URL_SAFE_NO_PAD.decode(part).map_err(|_| invalid());
    let header: ProtectedHeader =
        serde_json::from_slice(&decode(header)?).map_err(|_| invalid())?;
    let claims: AgentClaims = serde_json::from_slice(&decode(claims)?).map_err(|_| invalid())?;
    if header.typ != "nip-fi-agent+jwt"
        || claims.nostr_pubkey != agent
        || claims.nostr_owner_pubkey != owner
        || claims.iss != issuer
        || claims.aud != audience
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cached_assertion::{test_clock, unix_now};
    use axum::{http::HeaderMap, routing::post, Json, Router};
    use nostr::Event;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const REPO: &str = "https://tenant.example:8443/git/owner/repo.git";
    const AUDIENCE: &str = "https://tenant.example:8443";
    const ISSUER: &str = "https://issuer.example";
    const GRANT: &str = "test-agent-grant";

    fn decode_proof(header: &str) -> Event {
        let body = STANDARD
            .decode(header.strip_prefix("Nostr ").unwrap())
            .unwrap();
        let proof = Event::from_json(body).unwrap();
        proof.verify().unwrap();
        proof
    }

    fn event_tag<'a>(proof: &'a Event, name: &str) -> Option<&'a str> {
        proof.tags.iter().find_map(|tag| {
            let [key, value] = tag.as_slice() else {
                return None;
            };
            (key == name).then_some(value.as_str())
        })
    }

    fn claims(agent: &str, owner: &str) -> Value {
        json!({
            "iss": ISSUER, "aud": AUDIENCE, "sub": "ci-job", "jti": "test-grant",
            "nostr_pubkey": agent, "nostr_owner_pubkey": owner,
            "iat": unix_now(), "exp": unix_now() + 20,
        })
    }

    fn assertion(profile: &str, claims: &Value) -> String {
        let encode = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
        format!(
            "{}.{}.{}",
            encode(json!({"typ": profile, "alg": "ES256", "kid": "test"})),
            encode(claims.clone()),
            URL_SAFE_NO_PAD.encode([7u8; 64]),
        )
    }

    #[tokio::test]
    async fn ci_mints_for_its_agent_and_tenant_and_refreshes_between_git_requests() {
        test_clock::freeze(1_800_000_000);
        let keys = Keys::generate();
        let agent = keys.public_key().to_hex();
        let owner = Keys::generate().public_key();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let endpoint = format!("{base}{AGENT_ASSERTION_PATH}");
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let signer = CiGitSigner::new(keys, &base, GRANT, owner, ISSUER, REPO).unwrap();
        let handler = move |headers: HeaderMap, body: axum::body::Bytes| {
            let (agent, endpoint, calls) = (agent.clone(), endpoint.clone(), calls.clone());
            async move {
                assert_eq!(headers["authorization"], format!("Bearer {GRANT}"));
                let proof = decode_proof(headers["nostr-authorization"].to_str().unwrap());
                assert_eq!(proof.pubkey.to_hex(), agent);
                assert_eq!(event_tag(&proof, "u"), Some(endpoint.as_str()));
                assert_eq!(event_tag(&proof, "method"), Some("POST"));
                let hash = hex::encode(Sha256::digest(&body));
                assert_eq!(event_tag(&proof, "payload"), Some(hash.as_str()));
                let request: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(
                    request,
                    json!({"relay_url":"wss://tenant.example:8443", "nostr_pubkey":agent})
                );
                calls.fetch_add(1, Ordering::Relaxed);
                let claims = claims(&agent, &owner.to_hex());
                Json(json!({
                    "assertion": assertion("nip-fi-agent+jwt", &claims),
                    "nostr_pubkey": agent,
                    "expires_at": claims["exp"],
                }))
            }
        };
        let app = Router::new().route(AGENT_ASSERTION_PATH, post(handler));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let discovery = format!("{REPO}/info/refs?service=git-upload-pack");
        let rpc = format!("{REPO}/git-upload-pack");
        let get = signer.authorize("GET", &discovery).await.unwrap();
        let repeated = signer.authorize("GET", &discovery).await.unwrap();
        assert_eq!(observed.load(Ordering::Relaxed), 1);
        assert!(get.federated_identity == repeated.federated_identity);
        assert_ne!(get.event_id, repeated.event_id);
        test_clock::advance(21);
        let post = signer.authorize("POST", &rpc).await.unwrap();
        assert_eq!(observed.load(Ordering::Relaxed), 2);
        assert!(get.federated_identity != post.federated_identity);
        assert_ne!(get.event_id, post.event_id);
        for (headers, method, url) in [(get, "GET", discovery), (post, "POST", rpc)] {
            assert!(headers.authorization.is_sensitive());
            assert!(headers.federated_identity.is_sensitive());
            let proof = decode_proof(headers.authorization.to_str().unwrap());
            assert_eq!(proof.id.to_hex(), headers.event_id);
            assert_eq!(proof.pubkey, signer.keys.public_key());
            assert_eq!(event_tag(&proof, "u"), Some(url.as_str()));
            assert_eq!(event_tag(&proof, "method"), Some(method));
            assert_eq!(event_tag(&proof, "payload"), None);
        }
        server.abort();
    }

    #[test]
    fn mismatched_assertion_claims_fail_before_attachment() {
        let valid = claims("agent", "owner");
        let check = |profile: &str, claims: &Value| {
            validate_agent_assertion(
                &assertion(profile, claims),
                "agent",
                "owner",
                ISSUER,
                AUDIENCE,
            )
        };
        check("nip-fi-agent+jwt", &valid).unwrap();
        assert!(check("nip-fi+jwt", &valid).is_err());
        for claim in ["iss", "aud", "nostr_pubkey", "nostr_owner_pubkey"] {
            let mut wrong = valid.clone();
            wrong[claim] = json!("wrong");
            assert!(check("nip-fi-agent+jwt", &wrong).is_err(), "{claim}");
        }
    }
}
