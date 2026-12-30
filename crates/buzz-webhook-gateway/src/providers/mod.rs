//! Provider adapters: each one knows how its provider signs a delivery and
//! how to name the delivery and its event type. Adapters never see a secret
//! that the keyring has not opened for this request.
use crate::store::Provider;
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

/// Buildkite webhook verification.
pub mod buildkite;
/// GitHub webhook verification.
pub mod github;
mod hmac_signature;
/// Internal service webhook verification.
pub mod internal;
/// LaunchDarkly webhook verification.
pub mod launchdarkly;
/// PagerDuty v3 webhook verification.
pub mod pagerduty;
/// Rootly webhook verification.
pub mod rootly;

/// Upper bound on a provider delivery id; longer values are malformed.
pub const MAX_DELIVERY_ID_BYTES: usize = 256;
/// Upper bound on the derived event type; matches the deliveries table.
pub const MAX_EVENT_TYPE_BYTES: usize = 128;

/// An opened provider secret and the ID of its stored version.
pub struct VerificationSecret {
    pub id: Uuid,
    pub plaintext: Vec<u8>,
}

/// What an adapter establishes about a delivery after verifying it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub delivery_id: String,
    pub event_type: String,
    pub secret_id: Uuid,
}

/// Why a delivery was not accepted. Mapped to 400 or 401 by the intake
/// handler; the response never says which secret failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyError {
    MissingSignature,
    BadSignature,
    StaleTimestamp,
    MalformedHeaders,
    UnsupportedEvent,
}

/// When the owner must supply the shared secret that signs deliveries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretPolicy {
    /// The owner chooses the secret and must send it when creating the integration.
    Required,
    /// The provider generates the secret after the delivery URL exists; the owner adds it later.
    Optional,
}

/// Provider-specific verification and naming.
pub trait ProviderAdapter: Send + Sync {
    /// The provider this adapter serves.
    fn provider(&self) -> Provider;
    /// Whether creating an integration for this provider requires a secret.
    fn secret_policy(&self) -> SecretPolicy;
    /// Verify `body` against `headers` with any of the plaintext `secrets`.
    /// `secrets` are ordered with the current secret first and include retired secrets still
    /// inside their grace window.
    fn verify(
        &self,
        headers: &HeaderMap,
        body: &[u8],
        secrets: &[VerificationSecret],
        now: DateTime<Utc>,
        tolerance: Duration,
    ) -> Result<Verified, VerifyError>;
}

/// The adapter for a provider.
pub fn adapter(provider: Provider) -> &'static dyn ProviderAdapter {
    match provider {
        Provider::Buildkite => &buildkite::Buildkite,
        Provider::Github => &github::GitHub,
        Provider::Launchdarkly => &launchdarkly::LaunchDarkly,
        Provider::Internal => &internal::InternalProvider,
        Provider::Pagerduty => &pagerduty::PagerDuty,
        Provider::Rootly => &rootly::Rootly,
    }
}

pub(crate) fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Return the first secret matching any of the signatures.
pub(crate) fn matching_secret(
    secrets: &[VerificationSecret],
    message: &[u8],
    signatures: &[Vec<u8>],
) -> Option<Uuid> {
    use hmac::{Hmac, KeyInit, Mac};
    secrets.iter().find_map(|secret| {
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&secret.plaintext).ok()?;
        mac.update(message);
        signatures
            .iter()
            .any(|signature| mac.clone().verify_slice(signature).is_ok())
            .then_some(secret.id)
    })
}

#[cfg(test)]
fn test_secrets(secrets: &[Vec<u8>]) -> Vec<VerificationSecret> {
    secrets
        .iter()
        .enumerate()
        .map(|(index, plaintext)| VerificationSecret {
            id: Uuid::from_u128(index as u128 + 1),
            plaintext: plaintext.clone(),
        })
        .collect()
}

/// Event types are dotted lowercase identifiers such as `incident.triggered`.
pub(crate) fn valid_event_type(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_EVENT_TYPE_BYTES
        && value.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

pub(crate) fn valid_delivery_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_DELIVERY_ID_BYTES
        && value
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
}
