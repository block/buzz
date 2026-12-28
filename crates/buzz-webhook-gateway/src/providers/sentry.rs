//! Sentry integration platform issue alerts sign the raw body with the client
//! secret: <https://docs.sentry.io/integrations/integration-platform/webhooks/>.
use super::{
    header_str, matching_secret, valid_delivery_id, ProviderAdapter, SecretPolicy,
    VerificationSecret, Verified, VerifyError,
};
use crate::store::Provider;
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};

/// Verifies Sentry integration platform issue alert notifications.
pub struct Sentry;

impl ProviderAdapter for Sentry {
    fn provider(&self) -> Provider {
        Provider::Sentry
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
            header_str(headers, "sentry-hook-signature").ok_or(VerifyError::MissingSignature)?;
        let signature = hex::decode(signature).map_err(|_| VerifyError::MalformedHeaders)?;
        if signature.len() != 32 {
            return Err(VerifyError::MalformedHeaders);
        }
        let secret_id =
            matching_secret(secrets, body, &[signature]).ok_or(VerifyError::BadSignature)?;
        let payload: serde_json::Value =
            serde_json::from_slice(body).map_err(|_| VerifyError::UnsupportedEvent)?;
        if header_str(headers, "sentry-hook-resource") != Some("event_alert")
            || payload.get("action").and_then(|v| v.as_str()) != Some("triggered")
            || payload
                .pointer("/data/event/event_id")
                .and_then(|v| v.as_str())
                .filter(|id| valid_delivery_id(id))
                .is_none()
            || payload
                .pointer("/data/triggered_rule")
                .and_then(|v| v.as_str())
                .filter(|rule| !rule.is_empty())
                .is_none()
        {
            return Err(VerifyError::UnsupportedEvent);
        }
        // Sentry does not document a signed delivery ID. Identical signed bodies
        // deduplicate on replay while different alert rules remain distinct.
        Ok(Verified {
            delivery_id: hex::encode(Sha256::digest(body)),
            event_type: "event_alert.triggered".into(),
            secret_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::test_secrets;
    use hmac::{Hmac, KeyInit, Mac};

    const BODY: &[u8] = br#"{"action":"triggered","data":{"event":{"event_id":"e4874d664c3540c1a32eab185f12c5ab","issue_id":"1117540176"},"triggered_rule":"Important alert"},"installation":{"uuid":"example"}}"#;

    fn headers(body: &[u8]) -> HeaderMap {
        let mut mac = Hmac::<Sha256>::new_from_slice(b"client-secret").unwrap();
        mac.update(body);
        let mut headers = HeaderMap::new();
        headers.insert(
            "sentry-hook-signature",
            hex::encode(mac.finalize().into_bytes()).parse().unwrap(),
        );
        headers.insert("sentry-hook-resource", "event_alert".parse().unwrap());
        headers
    }

    fn verify(headers: &HeaderMap, body: &[u8]) -> Result<Verified, VerifyError> {
        Sentry.verify(
            headers,
            body,
            &test_secrets(&[b"client-secret".to_vec()]),
            Utc::now(),
            Duration::seconds(300),
        )
    }

    #[test]
    fn signed_issue_alert_replay_and_raw_body() {
        let mut h = headers(BODY);
        // Generated independently with openssl dgst -sha256 -hmac.
        h.insert(
            "sentry-hook-signature",
            "08dd9152e91b5ecb872f5a2bde9a5e2389f5c611b49f5b4f9845c29a3930fd1e"
                .parse()
                .unwrap(),
        );
        let verified = verify(&h, BODY).unwrap();
        assert_eq!(verified.event_type, "event_alert.triggered");
        assert_eq!(verified, verify(&h, BODY).unwrap());
        assert_eq!(verify(&h, b"{}"), Err(VerifyError::BadSignature));
        let other = br#"{"action":"triggered","data":{"event":{"event_id":"e4874d664c3540c1a32eab185f12c5ab"},"triggered_rule":"Another alert"}}"#;
        assert_ne!(
            verified.delivery_id,
            verify(&headers(other), other).unwrap().delivery_id
        );
    }

    #[test]
    fn rejects_unrelated_or_unsigned_events() {
        assert_eq!(
            verify(&HeaderMap::new(), BODY),
            Err(VerifyError::MissingSignature)
        );
        let mut h = headers(BODY);
        h.insert("sentry-hook-resource", "issue".parse().unwrap());
        assert_eq!(verify(&h, BODY), Err(VerifyError::UnsupportedEvent));
        for body in [
            &b"{}"[..],
            br#"{"action":"resolved","data":{"event":{"event_id":"x"},"triggered_rule":"rule"}}"#,
            br#"{"action":"triggered","data":{"event":{},"triggered_rule":"rule"}}"#,
        ] {
            assert_eq!(
                verify(&headers(body), body),
                Err(VerifyError::UnsupportedEvent)
            );
        }
        let mut h = headers(BODY);
        h.insert("sentry-hook-signature", "bad".parse().unwrap());
        assert_eq!(verify(&h, BODY), Err(VerifyError::MalformedHeaders));
    }
}
