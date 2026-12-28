//! Signed senders: any service without a webhook format of its own (for example
//! a CRM callout or a scheduled job) signs `t.raw_body` with HMAC-SHA256 and
//! sends `X-Buzz-Signature: t=<unix seconds>,v1=<hex>`. The body names its own
//! delivery with a top-level `event_id` and its kind with a top-level
//! `event_type`, for example `case.updated`. Unlike `internal`, deliveries are
//! timestamped, so this provider can be served on a public intake host.
use super::{
    header_str, matching_secret, valid_delivery_id, valid_event_type, ProviderAdapter,
    SecretPolicy, VerificationSecret, Verified, VerifyError,
};
use crate::store::Provider;
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};

const SIGNATURE_HEADER: &str = "x-buzz-signature";
const EVENT_ID_FIELD: &str = "event_id";
const EVENT_TYPE_FIELD: &str = "event_type";

/// Verifies timestamped deliveries from a signed sender.
pub struct SignedSender;

/// The `t` and `v1` parameters of the signature header, each exactly once.
fn parse_header(header: &str) -> Result<(&str, Vec<u8>), VerifyError> {
    let mut timestamp = None;
    let mut signature = None;
    for part in header.split(',') {
        let (key, value) = part
            .trim()
            .split_once('=')
            .ok_or(VerifyError::MalformedHeaders)?;
        match key.trim() {
            "t" if timestamp.is_none() => timestamp = Some(value.trim()),
            "v1" if signature.is_none() => signature = Some(value.trim()),
            _ => return Err(VerifyError::MalformedHeaders),
        }
    }
    let timestamp = timestamp.ok_or(VerifyError::MalformedHeaders)?;
    if timestamp.is_empty() || !timestamp.bytes().all(|b| b.is_ascii_digit()) {
        return Err(VerifyError::MalformedHeaders);
    }
    let signature = signature.ok_or(VerifyError::MalformedHeaders)?;
    if signature.len() != 64 {
        return Err(VerifyError::MalformedHeaders);
    }
    let signature = hex::decode(signature).map_err(|_| VerifyError::MalformedHeaders)?;
    Ok((timestamp, signature))
}

impl ProviderAdapter for SignedSender {
    fn provider(&self) -> Provider {
        Provider::Signed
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
        let header = header_str(headers, SIGNATURE_HEADER).ok_or(VerifyError::MissingSignature)?;
        let (timestamp, signature) = parse_header(header)?;
        let seconds: i64 = timestamp
            .parse()
            .map_err(|_| VerifyError::MalformedHeaders)?;
        let signed_at =
            DateTime::from_timestamp(seconds, 0).ok_or(VerifyError::MalformedHeaders)?;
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
        let delivery_id = payload
            .get(EVENT_ID_FIELD)
            .and_then(|v| v.as_str())
            .filter(|id| valid_delivery_id(id))
            .ok_or(VerifyError::UnsupportedEvent)?;
        let event_type = payload
            .get(EVENT_TYPE_FIELD)
            .and_then(|v| v.as_str())
            .filter(|t| valid_event_type(t))
            .ok_or(VerifyError::UnsupportedEvent)?;
        Ok(Verified {
            secret_id,
            delivery_id: delivery_id.to_owned(),
            event_type: event_type.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::test_secrets;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    const BODY: &[u8] = br#"{"event_id":"500xx000001-1","event_type":"case.updated","case":{"status":"Escalated"}}"#;
    const NOW: i64 = 1_700_000_000;

    fn sign(secret: &[u8], timestamp: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(timestamp.as_bytes());
        mac.update(b".");
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(SIGNATURE_HEADER, value.parse().unwrap());
        headers
    }

    fn signed(timestamp: i64, body: &[u8]) -> HeaderMap {
        let t = timestamp.to_string();
        headers(&format!("t={t},v1={}", sign(b"example-secret", &t, body)))
    }

    fn verify(headers: &HeaderMap, body: &[u8]) -> Result<Verified, VerifyError> {
        let secrets = test_secrets(&[b"example-secret".to_vec()]);
        let now = DateTime::from_timestamp(NOW, 0).unwrap();
        SignedSender.verify(headers, body, &secrets, now, Duration::seconds(300))
    }

    #[test]
    fn fixed_vector_binds_timestamp_and_body() {
        // Independently generated with
        // printf '%s' "1700000000.$BODY" | openssl dgst -sha256 -hmac example-secret
        let header = headers(
            "t=1700000000,v1=6d76e3424680fda6b42cba434884d87437e21cd46c8f38a7aff0ddf7efe3a248",
        );
        let verified = verify(&header, BODY).unwrap();
        assert_eq!(verified.delivery_id, "500xx000001-1");
        assert_eq!(verified.event_type, "case.updated");
        assert_eq!(verified.secret_id, uuid::Uuid::from_u128(1));
    }

    #[test]
    fn tampering_with_body_timestamp_or_secret_is_rejected() {
        let header = signed(NOW, BODY);
        let other_body = br#"{"event_id":"500xx000001-1","event_type":"case.updated","case":{"status":"Closed"}}"#;
        assert_eq!(
            verify(&header, other_body).unwrap_err(),
            VerifyError::BadSignature
        );
        let t = NOW.to_string();
        let signature = sign(b"example-secret", &t, BODY);
        let shifted = headers(&format!("t={},v1={signature}", NOW + 1));
        assert_eq!(
            verify(&shifted, BODY).unwrap_err(),
            VerifyError::BadSignature
        );
        let wrong_secret = headers(&format!("t={t},v1={}", sign(b"other", &t, BODY)));
        assert_eq!(
            verify(&wrong_secret, BODY).unwrap_err(),
            VerifyError::BadSignature
        );
        // The timestamp is bound with a separator, so moving a digit between
        // the timestamp and the body changes the signed message.
        let unseparated = {
            let mut mac = Hmac::<Sha256>::new_from_slice(b"example-secret").unwrap();
            mac.update(t.as_bytes());
            mac.update(BODY);
            hex::encode(mac.finalize().into_bytes())
        };
        assert_eq!(
            verify(&headers(&format!("t={t},v1={unseparated}")), BODY).unwrap_err(),
            VerifyError::BadSignature
        );
    }

    #[test]
    fn stale_and_future_timestamps_are_rejected_after_the_signature_check() {
        assert_eq!(
            verify(&signed(NOW - 301, BODY), BODY).unwrap_err(),
            VerifyError::StaleTimestamp
        );
        assert_eq!(
            verify(&signed(NOW + 301, BODY), BODY).unwrap_err(),
            VerifyError::StaleTimestamp
        );
        assert!(verify(&signed(NOW - 300, BODY), BODY).is_ok());
        assert!(verify(&signed(NOW + 300, BODY), BODY).is_ok());
    }

    #[test]
    fn missing_and_malformed_headers_are_classified() {
        assert_eq!(
            verify(&HeaderMap::new(), BODY).unwrap_err(),
            VerifyError::MissingSignature
        );
        let t = NOW.to_string();
        let good = sign(b"example-secret", &t, BODY);
        for value in [
            String::new(),
            format!("v1={good}"),
            format!("t={t}"),
            format!("t={t},v1={good},v1={good}"),
            format!("t={t},t={t},v1={good}"),
            format!("t={t},v1={good},extra=1"),
            format!("t=-{t},v1={good}"),
            format!("t=+{t},v1={good}"),
            format!("t=,v1={good}"),
            format!("t=17e8,v1={good}"),
            format!("t=99999999999999999999,v1={good}"),
            format!("t=9223372036854775807,v1={good}"),
            format!("t={t},v1={}", &good[..62]),
            format!("t={t},v1={}zz", &good[..62]),
            format!("t={t},v1=sha256={good}"),
            format!("t={t};v1={good}"),
        ] {
            assert_eq!(
                verify(&headers(&value), BODY).unwrap_err(),
                VerifyError::MalformedHeaders,
                "{value}"
            );
        }
        // Whitespace around parameters and either order are accepted.
        assert!(verify(&headers(&format!(" v1={good} , t={t} ")), BODY).is_ok());
        assert!(verify(&headers(&format!("t = {t},v1 = {good}")), BODY).is_ok());
        // Uppercase hex is accepted.
        assert!(verify(&headers(&format!("t={t},v1={}", good.to_uppercase())), BODY).is_ok());
    }

    #[test]
    fn body_must_name_a_valid_event_id_and_type() {
        for body in [
            &b"not json"[..],
            br#"[]"#,
            br#"{"event_type":"case.updated"}"#,
            br#"{"event_id":"","event_type":"case.updated"}"#,
            br#"{"event_id":7,"event_type":"case.updated"}"#,
            br#"{"event_id":"has space","event_type":"case.updated"}"#,
            br#"{"event_id":"e1"}"#,
            br#"{"event_id":"e1","event_type":""}"#,
            br#"{"event_id":"e1","event_type":"Case.Updated"}"#,
            br#"{"event_id":"e1","event_type":{"name":"case.updated"}}"#,
            br#"{"case":{"event_id":"e1","event_type":"case.updated"}}"#,
        ] {
            assert_eq!(
                verify(&signed(NOW, body), body).unwrap_err(),
                VerifyError::UnsupportedEvent,
                "{}",
                String::from_utf8_lossy(body)
            );
        }
        let long_id = format!(
            r#"{{"event_id":"{}","event_type":"case.updated"}}"#,
            "a".repeat(crate::providers::MAX_DELIVERY_ID_BYTES + 1)
        );
        assert_eq!(
            verify(&signed(NOW, long_id.as_bytes()), long_id.as_bytes()).unwrap_err(),
            VerifyError::UnsupportedEvent
        );
    }

    #[test]
    fn a_retired_secret_still_verifies_and_is_reported() {
        let secrets = test_secrets(&[b"new-secret".to_vec(), b"example-secret".to_vec()]);
        let now = DateTime::from_timestamp(NOW, 0).unwrap();
        let verified = SignedSender
            .verify(
                &signed(NOW, BODY),
                BODY,
                &secrets,
                now,
                Duration::seconds(300),
            )
            .unwrap();
        assert_eq!(verified.secret_id, uuid::Uuid::from_u128(2));
    }
}
