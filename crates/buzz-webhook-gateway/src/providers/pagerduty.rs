//! PagerDuty v3 webhooks sign the raw body with HMAC-SHA256 and send one or
//! more `v1=<hex>` signatures in `X-PagerDuty-Signature`; during a
//! provider-side rotation both the old and new signature are present.
use super::{signed_event, ProviderAdapter, SecretPolicy, VerificationSecret, Verified, VerifyError};
use crate::store::Provider;
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};

const SIGNATURE_HEADER: &str = "x-pagerduty-signature";

/// PagerDuty adapter: delivery id from `event.id`, type from
/// `event.event_type`.
pub struct PagerDuty;

impl ProviderAdapter for PagerDuty {
    fn provider(&self) -> Provider {
        Provider::Pagerduty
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
        signed_event::verify(SIGNATURE_HEADER, "/event/id", headers, body, secrets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    fn sign(secret: &[u8], body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        format!("v1={}", hex::encode(mac.finalize().into_bytes()))
    }

    fn headers(signature: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(SIGNATURE_HEADER, signature.parse().unwrap());
        h
    }

    fn verify(h: &HeaderMap, body: &[u8], secrets: &[Vec<u8>]) -> Result<Verified, VerifyError> {
        PagerDuty.verify(
            h,
            body,
            &super::super::test_secrets(secrets),
            Utc::now(),
            Duration::seconds(300),
        )
    }

    const BODY: &[u8] = br#"{"event":{"id":"01BRB6ZP4M6T8ZG4X6BP63ZB9P","event_type":"incident.triggered","resource_type":"incident","occurred_at":"2024-05-01T12:00:00.169Z","data":{"id":"PGR0VU2"}}}"#;

    #[test]
    fn any_listed_signature_under_any_active_secret_verifies() {
        let current = b"current".to_vec();
        let previous = b"previous".to_vec();
        let other = b"someone-else".to_vec();
        let rotated = format!("{},{}", sign(&other, BODY), sign(&previous, BODY));
        let verified = verify(
            &headers(&rotated),
            BODY,
            &[current.clone(), previous.clone()],
        )
        .unwrap();
        assert_eq!(verified.secret_id, uuid::Uuid::from_u128(2));
        assert_eq!(verified.delivery_id, "01BRB6ZP4M6T8ZG4X6BP63ZB9P");
        assert_eq!(verified.event_type, "incident.triggered");
        assert_eq!(
            verify(&headers(&rotated), BODY, std::slice::from_ref(&current)).unwrap_err(),
            VerifyError::BadSignature
        );
        let both = format!("{},{}", sign(&previous, BODY), sign(&current, BODY));
        let verified = verify(&headers(&both), BODY, &[current, previous]).unwrap();
        assert_eq!(verified.secret_id, uuid::Uuid::from_u128(1));
    }

    #[test]
    fn malformed_or_missing_signatures_are_rejected_before_hashing() {
        let secret = b"s".to_vec();
        assert_eq!(
            verify(&HeaderMap::new(), BODY, std::slice::from_ref(&secret)).unwrap_err(),
            VerifyError::MissingSignature
        );
        for bad in [
            "",
            "sha256=abcd",
            "v1=zz",
            "v1=abcd",
            &format!("{},", sign(&secret, BODY)),
        ] {
            assert_eq!(
                verify(&headers(bad), BODY, std::slice::from_ref(&secret)).unwrap_err(),
                VerifyError::MalformedHeaders,
                "{bad:?}"
            );
        }
        let many = vec![sign(&secret, BODY); 9].join(",");
        assert_eq!(
            verify(&headers(&many), BODY, std::slice::from_ref(&secret)).unwrap_err(),
            VerifyError::MalformedHeaders
        );
    }

    #[test]
    fn verified_bodies_still_need_a_well_formed_event() {
        let secret = b"s".to_vec();
        for body in [
            &b"not json"[..],
            br#"{"event":{"event_type":"incident.triggered"}}"#,
            br#"{"event":{"id":"x","event_type":"Incident Triggered"}}"#,
            br#"{"event":{"id":"","event_type":"incident.triggered"}}"#,
        ] {
            assert_eq!(
                verify(
                    &headers(&sign(&secret, body)),
                    body,
                    std::slice::from_ref(&secret)
                )
                .unwrap_err(),
                VerifyError::UnsupportedEvent,
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        let no_time =
            br#"{"event":{"id":"x","event_type":"incident.resolved","occurred_at":"yesterday"}}"#;
        let verified = verify(
            &headers(&sign(&secret, no_time)),
            no_time,
            std::slice::from_ref(&secret),
        )
        .unwrap();
        assert_eq!(verified.event_type, "incident.resolved");
    }
}
