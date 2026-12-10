//! The headless Git signer. The trusted launcher holds the agent key and
//! the issuer grant; the Git process receives only the carrier's handle.
//! The issuer grant establishes identity. Repo access comes from the relay's
//! repository grant and the same authority checks used for other Git callers.

use base64::{engine::general_purpose::STANDARD, engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use nostr::{JsonUtil, Keys, PublicKey};
use serde::Deserialize;

use crate::error::CliError;
use crate::federated_identity::{
    canonical_relay_url, nip98_event, AdapterSession, FEDERATED_IDENTITY_ADAPTER_ENV,
};
use buzz_git_carrier::{self as git_carrier, Headers, Proxy, Scope, Signer};

const AGENT_ASSERTION_PATH: &str = "/v1/nip-fi/agent-assertion";
const GRANT_ENV: &str = "BUZZ_FEDERATED_IDENTITY_AGENT_GRANT";
const OWNER_ENV: &str = "BUZZ_FEDERATED_IDENTITY_AGENT_OWNER";
const ISSUER_ENV: &str = "BUZZ_FEDERATED_IDENTITY_AGENT_ISSUER";
const KEY_ENV: &str = "BUZZ_PRIVATE_KEY";

/// Agent enrollment settings to remove before launching any Git subprocess.
pub(crate) const ENROLLMENT_ENV: &[&str] = &[GRANT_ENV, OWNER_ENV, ISSUER_ENV];

/// Start the shared carrier in the launcher when a CI enrollment is configured.
pub(crate) async fn start(repo_url: &str, service: &str) -> Result<Option<Proxy>, CliError> {
    let Some(signer) = CiGitSigner::from_env(repo_url)? else {
        return Ok(None);
    };
    let scope = Scope::parse(repo_url, service).map_err(CliError::Usage)?;
    git_carrier::start(scope, signer)
        .await
        .map(Some)
        .map_err(CliError::Other)
}

/// An enrolled CI agent bound to the tenant selected by this Git invocation.
struct CiGitSigner {
    keys: Keys,
    assertion: AdapterSession,
    owner: String,
    issuer: String,
    audience: String,
}

impl CiGitSigner {
    /// An enrolled grant selects CI explicitly. Partial enrollment settings
    /// fail closed instead of falling through to a different identity.
    fn from_env(repo_url: &str) -> Result<Option<Self>, CliError> {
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
        let url = url::Url::parse(repo_url)
            .map_err(|_| CliError::Usage("invalid CI Git repository URL".into()))?;
        let loopback = match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain(name)) => name == "localhost",
            None => false,
        };
        if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
            return Err(CliError::Usage(
                "CI Git requires an HTTPS repository URL".into(),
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
    async fn authorize(&self, method: &str, url: &str) -> Result<Headers, CliError> {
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
        Ok(Headers {
            authorization: format!("Nostr {}", STANDARD.encode(proof.as_json())),
            federated_identity: format!("Bearer {assertion}"),
        })
    }
}

impl Signer for CiGitSigner {
    async fn sign(&self, method: &str, url: &str) -> Result<Headers, String> {
        self.authorize(method, url)
            .await
            .map_err(|error| error.to_string())
    }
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
        let pubkey = keys.public_key();
        let agent = pubkey.to_hex();
        let owner = Keys::generate().public_key();
        let relay_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay_listener.local_addr().unwrap();
        let repo = format!("http://{relay_addr}/git/owner/repo");
        let (seen, mut proofs) = tokio::sync::mpsc::channel(3);
        let relay = Router::new().fallback(move |headers: HeaderMap| {
            let seen = seen.clone();
            async move {
                assert!(!headers.contains_key(git_carrier::SECRET_HEADER));
                seen.try_send(headers).unwrap();
                "ok"
            }
        });
        let relay_server =
            tokio::spawn(async move { axum::serve(relay_listener, relay).await.unwrap() });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let endpoint = format!("{base}{AGENT_ASSERTION_PATH}");
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let signer = CiGitSigner::new(keys, &base, GRANT, owner, ISSUER, &repo).unwrap();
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
                    json!({"relay_url": format!("wss://{relay_addr}"), "nostr_pubkey":agent})
                );
                calls.fetch_add(1, Ordering::Relaxed);
                let mut claims = claims(&agent, &owner.to_hex());
                claims["aud"] = json!(format!("https://{relay_addr}"));
                Json(json!({
                    "assertion": assertion("nip-fi-agent+jwt", &claims),
                    "nostr_pubkey": agent,
                    "expires_at": claims["exp"],
                }))
            }
        };
        let app = Router::new().route(AGENT_ASSERTION_PATH, post(handler));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let proxy = git_carrier::start(Scope::parse(&repo, "git-upload-pack").unwrap(), signer)
            .await
            .unwrap();
        let client = buzz_core::http::client_builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let discovery = "/info/refs?service=git-upload-pack";
        let rpc = "/git-upload-pack";
        let round_trip = |method, path| {
            client
                .request(method, format!("{}{path}", proxy.local_url()))
                .header(git_carrier::SECRET_HEADER, &proxy.secret)
                .send()
        };
        let get = reqwest::Method::GET;
        let post = reqwest::Method::POST;
        round_trip(get.clone(), discovery)
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let initial = proofs.try_recv().unwrap();
        round_trip(get, discovery)
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let repeated = proofs.try_recv().unwrap();
        assert_eq!(observed.load(Ordering::Relaxed), 1);
        assert!(initial["nostr-federated-identity"] == repeated["nostr-federated-identity"]);
        let get_id = decode_proof(initial["authorization"].to_str().unwrap()).id;
        assert_ne!(
            get_id,
            decode_proof(repeated["authorization"].to_str().unwrap()).id
        );
        test_clock::advance(21);
        round_trip(post, rpc)
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let refreshed = proofs.try_recv().unwrap();
        assert_eq!(observed.load(Ordering::Relaxed), 2);
        assert!(initial["nostr-federated-identity"] != refreshed["nostr-federated-identity"]);
        assert_ne!(
            get_id,
            decode_proof(refreshed["authorization"].to_str().unwrap()).id
        );
        for (headers, method, path) in [(initial, "GET", discovery), (refreshed, "POST", rpc)] {
            let proof = decode_proof(headers["authorization"].to_str().unwrap());
            let url = format!("{repo}{path}");
            assert_eq!(proof.pubkey, pubkey);
            assert_eq!(event_tag(&proof, "u"), Some(url.as_str()));
            assert_eq!(event_tag(&proof, "method"), Some(method));
            assert_eq!(event_tag(&proof, "payload"), None);
        }
        server.abort();
        relay_server.abort();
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
