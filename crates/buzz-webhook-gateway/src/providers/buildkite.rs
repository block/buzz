//! Buildkite signs `timestamp.raw_body` with HMAC-SHA256.
use super::{
    header_str, matching_secret, valid_delivery_id, ProviderAdapter, SecretPolicy,
    VerificationSecret, Verified, VerifyError,
};
use crate::store::Provider;
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};

/// Verifies Buildkite build completion notifications.
pub struct Buildkite;

impl ProviderAdapter for Buildkite {
    fn provider(&self) -> Provider {
        Provider::Buildkite
    }
    fn secret_policy(&self) -> SecretPolicy {
        SecretPolicy::Required
    }

    fn verify(
        &self,
        headers: &HeaderMap,
        body: &[u8],
        secrets: &[VerificationSecret],
        now: DateTime<Utc>,
        tolerance: Duration,
    ) -> Result<Verified, VerifyError> {
        let header =
            header_str(headers, "x-buildkite-signature").ok_or(VerifyError::MissingSignature)?;
        let mut timestamp = None;
        let mut signature = None;
        for part in header.split(',') {
            let (key, value) = part
                .trim()
                .split_once('=')
                .ok_or(VerifyError::MalformedHeaders)?;
            match key.trim() {
                "timestamp" if timestamp.is_none() => timestamp = Some(value.trim()),
                "signature" if signature.is_none() => signature = Some(value.trim()),
                _ => return Err(VerifyError::MalformedHeaders),
            }
        }
        let timestamp = timestamp.ok_or(VerifyError::MalformedHeaders)?;
        let seconds: i64 = timestamp
            .parse()
            .map_err(|_| VerifyError::MalformedHeaders)?;
        let signed_at =
            DateTime::from_timestamp(seconds, 0).ok_or(VerifyError::MalformedHeaders)?;
        let signature = signature.ok_or(VerifyError::MalformedHeaders)?;
        if signature.len() != 64 {
            return Err(VerifyError::MalformedHeaders);
        }
        let signature = hex::decode(signature).map_err(|_| VerifyError::MalformedHeaders)?;
        let mut message = Vec::with_capacity(timestamp.len() + 1 + body.len());
        message.extend_from_slice(timestamp.as_bytes());
        message.push(b'.');
        message.extend_from_slice(body);
        let secret_id =
            matching_secret(secrets, &message, &[signature]).ok_or(VerifyError::BadSignature)?;
        if now.signed_duration_since(signed_at).abs() > tolerance {
            return Err(VerifyError::StaleTimestamp);
        }
        let payload: serde_json::Value =
            serde_json::from_slice(body).map_err(|_| VerifyError::UnsupportedEvent)?;
        if payload.get("event").and_then(|v| v.as_str()) != Some("build.finished") {
            return Err(VerifyError::UnsupportedEvent);
        }
        let _build_id = payload
            .pointer("/build/id")
            .and_then(|v| v.as_str())
            .filter(|id| valid_delivery_id(id))
            .ok_or(VerifyError::UnsupportedEvent)?;
        payload
            .pointer("/pipeline/id")
            .and_then(|v| v.as_str())
            .filter(|id| valid_delivery_id(id))
            .ok_or(VerifyError::UnsupportedEvent)?;
        // The body is authenticated and stable on replay, while distinct completion
        // notifications for the same build can carry different state.
        let delivery_id = hex::encode(Sha256::digest(body));
        Ok(Verified {
            delivery_id,
            event_type: "build.finished".into(),
            secret_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::test_secrets;

    #[test]
    fn official_signature_format_binds_timestamp_and_body() {
        let body = br#"{"event":"build.finished","build":{"id":"build-42"},"pipeline":{"id":"pipeline-1"}}"#;
        // Independently generated with openssl HMAC-SHA256 and example-token.
        let mut headers = HeaderMap::new();
        headers.insert("x-buildkite-signature", "timestamp=1700000000,signature=c30a7946bd304b38e3b28d00ee84852e0604a5b4d57c774fd3b6ca065a203c85".parse().unwrap());
        let secrets = test_secrets(&[b"example-token".to_vec()]);
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let verify = |body: &[u8], headers: &HeaderMap| {
            Buildkite.verify(headers, body, &secrets, now, Duration::seconds(300))
        };
        assert_eq!(verify(body, &headers).unwrap().event_type, "build.finished");
        assert_eq!(
            verify(b"{}", &headers).unwrap_err(),
            VerifyError::BadSignature
        );
        headers.insert("x-buildkite-signature", "timestamp=1700000001,signature=c30a7946bd304b38e3b28d00ee84852e0604a5b4d57c774fd3b6ca065a203c85".parse().unwrap());
        assert_eq!(
            verify(body, &headers).unwrap_err(),
            VerifyError::BadSignature
        );
        headers.insert("x-buildkite-signature", "timestamp=1700000000,timestamp=1700000000,signature=c30a7946bd304b38e3b28d00ee84852e0604a5b4d57c774fd3b6ca065a203c85".parse().unwrap());
        assert_eq!(
            verify(body, &headers).unwrap_err(),
            VerifyError::MalformedHeaders
        );
    }

    fn signed_headers(body: &[u8], timestamp: i64) -> HeaderMap {
        use hmac::{Hmac, KeyInit, Mac};
        let mut mac = Hmac::<Sha256>::new_from_slice(b"example-token").unwrap();
        mac.update(format!("{timestamp}.").as_bytes());
        mac.update(body);
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-buildkite-signature",
            format!(
                "timestamp={timestamp},signature={}",
                hex::encode(mac.finalize().into_bytes())
            )
            .parse()
            .unwrap(),
        );
        headers
    }

    #[test]
    fn malformed_and_missing_signatures_are_classified() {
        let body = br#"{"event":"build.finished","build":{"id":"b"},"pipeline":{"id":"p"}}"#;
        let secrets = test_secrets(&[b"example-token".to_vec()]);
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let verify = |headers: &HeaderMap| {
            Buildkite.verify(headers, body, &secrets, now, Duration::seconds(300))
        };
        assert_eq!(
            verify(&HeaderMap::new()).unwrap_err(),
            VerifyError::MissingSignature
        );
        let valid_signature = "a".repeat(64);
        let malformed = [
            "".to_owned(),
            "timestamp".to_owned(),
            format!("signature={valid_signature}"),
            "timestamp=1700000000".to_owned(),
            format!("timestamp=1700000000,signature={valid_signature},signature={valid_signature}"),
            format!("timestamp=1700000000,signature={valid_signature},unknown=x"),
            format!("timestamp=invalid,signature={valid_signature}"),
            format!("timestamp=9223372036854775807,signature={valid_signature}"),
            "timestamp=1700000000,signature=ab".to_owned(),
            format!("timestamp=1700000000,signature={}", "z".repeat(64)),
        ];
        for value in malformed {
            let mut headers = HeaderMap::new();
            headers.insert("x-buildkite-signature", value.parse().unwrap());
            assert_eq!(
                verify(&headers).unwrap_err(),
                VerifyError::MalformedHeaders,
                "{value}"
            );
        }
    }

    #[test]
    fn timestamp_tolerance_has_inclusive_boundaries() {
        let body = br#"{"event":"build.finished","build":{"id":"b"},"pipeline":{"id":"p"}}"#;
        let secrets = test_secrets(&[b"example-token".to_vec()]);
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        for delta in [-301, -300, 300, 301] {
            let headers = signed_headers(body, now.timestamp() + delta);
            let result = Buildkite.verify(&headers, body, &secrets, now, Duration::seconds(300));
            if delta == -300 || delta == 300 {
                assert!(result.is_ok(), "delta {delta}: {result:?}");
            } else {
                assert_eq!(
                    result.unwrap_err(),
                    VerifyError::StaleTimestamp,
                    "delta {delta}"
                );
            }
        }
    }

    #[test]
    fn authenticated_payload_requires_event_and_valid_ids() {
        let secrets = test_secrets(&[b"example-token".to_vec()]);
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        for body in [
            &b"not json"[..],
            br#"{"build":{"id":"b"},"pipeline":{"id":"p"}}"#,
            br#"{"event":"build.running","build":{"id":"b"},"pipeline":{"id":"p"}}"#,
            br#"{"event":"build.finished","pipeline":{"id":"p"}}"#,
            br#"{"event":"build.finished","build":{"id":""},"pipeline":{"id":"p"}}"#,
            br#"{"event":"build.finished","build":{"id":42},"pipeline":{"id":"p"}}"#,
            br#"{"event":"build.finished","build":{"id":"b"}}"#,
            br#"{"event":"build.finished","build":{"id":"b"},"pipeline":{"id":"bad id"}}"#,
            br#"{"event":"build.finished","build":{"id":"b"},"pipeline":{"id":42}}"#,
        ] {
            let headers = signed_headers(body, now.timestamp());
            assert_eq!(
                Buildkite
                    .verify(&headers, body, &secrets, now, Duration::seconds(300))
                    .unwrap_err(),
                VerifyError::UnsupportedEvent,
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }
}
