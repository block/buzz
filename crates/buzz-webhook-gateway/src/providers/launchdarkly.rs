//! LaunchDarkly signs the raw payload with HMAC-SHA256.
use super::{
    header_str, matching_secret, valid_delivery_id, ProviderAdapter, SecretPolicy,
    VerificationSecret, Verified, VerifyError,
};
use crate::store::Provider;
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};

/// Verifies LaunchDarkly change-history webhooks.
pub struct LaunchDarkly;

impl ProviderAdapter for LaunchDarkly {
    fn provider(&self) -> Provider {
        Provider::Launchdarkly
    }

    fn secret_policy(&self) -> SecretPolicy {
        SecretPolicy::Required
    }

    fn verify(
        &self,
        headers: &HeaderMap,
        body: &[u8],
        secrets: &[VerificationSecret],
        _now: DateTime<Utc>,
        _tolerance: Duration,
    ) -> Result<Verified, VerifyError> {
        let signature =
            header_str(headers, "x-ld-signature").ok_or(VerifyError::MissingSignature)?;
        if signature.len() != 64 {
            return Err(VerifyError::MalformedHeaders);
        }
        let signature = hex::decode(signature).map_err(|_| VerifyError::MalformedHeaders)?;
        let secret_id =
            matching_secret(secrets, body, &[signature]).ok_or(VerifyError::BadSignature)?;
        let payload: serde_json::Value =
            serde_json::from_slice(body).map_err(|_| VerifyError::UnsupportedEvent)?;
        if payload.get("kind").and_then(|v| v.as_str()) != Some("flag") {
            return Err(VerifyError::UnsupportedEvent);
        }
        let delivery_id = payload
            .get("_id")
            .and_then(|v| v.as_str())
            .filter(|id| valid_delivery_id(id))
            .ok_or(VerifyError::UnsupportedEvent)?;
        Ok(Verified {
            delivery_id: delivery_id.to_owned(),
            event_type: "flag".into(),
            secret_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::test_secrets;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    fn signed(body: &[u8], secret: &[u8]) -> HeaderMap {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-ld-signature",
            hex::encode(mac.finalize().into_bytes()).parse().unwrap(),
        );
        headers
    }

    #[test]
    fn verifies_raw_payload_and_uses_signed_audit_id() {
        let body = br#"{"_id":"audit-42","kind":"flag","name":"Example"}"#;
        let secrets = test_secrets(&[b"new".to_vec(), b"old".to_vec()]);
        // Raw HMAC-SHA256 generated independently with openssl.
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-ld-signature",
            "4bf3aefea93e8e750d5feade4bcc0b8b767f8ce659a5b9e6775f1d14e7d92116"
                .parse()
                .unwrap(),
        );
        let verify = |headers: &HeaderMap, body: &[u8]| {
            LaunchDarkly.verify(headers, body, &secrets, Utc::now(), Duration::seconds(300))
        };
        let verified = verify(&headers, body).unwrap();
        assert_eq!(verified.delivery_id, "audit-42");
        assert_eq!(verified.event_type, "flag");
        assert_eq!(verified.secret_id, uuid::Uuid::from_u128(2));
        assert_eq!(
            verify(&headers, br#"{"_id":"audit-43"}"#),
            Err(VerifyError::BadSignature)
        );
        assert_eq!(
            verify(&HeaderMap::new(), body),
            Err(VerifyError::MissingSignature)
        );
        let mut malformed = HeaderMap::new();
        malformed.insert("x-ld-signature", "sha256=abcd".parse().unwrap());
        assert_eq!(verify(&malformed, body), Err(VerifyError::MalformedHeaders));
        for bad in [
            b"{}".as_slice(),
            br#"{"_id":"","kind":"flag"}"#,
            br#"{"_id":"audit-43","kind":"member"}"#,
            b"not json",
        ] {
            assert_eq!(
                verify(&signed(bad, b"old"), bad),
                Err(VerifyError::UnsupportedEvent)
            );
        }
    }
}
