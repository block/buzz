//! Internal services sign the raw webhook body with a v1 HMAC.
use super::{signed_event, ProviderAdapter, SecretPolicy, VerificationSecret, Verified, VerifyError};
use crate::store::Provider;
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};

const SIGNATURE_HEADER: &str = "x-internal-signature";

/// Internal service adapter: delivery id from the top-level `event_id`, type from
/// `event.event_type`.
pub struct Internal;

impl ProviderAdapter for Internal {
    fn provider(&self) -> Provider {
        Provider::Internal
    }

    fn secret_policy(&self) -> SecretPolicy {
        SecretPolicy::Optional
    }

    fn verify(
        &self,
        headers: &HeaderMap,
        body: &[u8],
        secrets: &[VerificationSecret],
        _now: DateTime<Utc>,
        _tolerance: Duration,
    ) -> Result<Verified, VerifyError> {
        signed_event::verify(SIGNATURE_HEADER, "/event_id", headers, body, secrets)
    }
}
