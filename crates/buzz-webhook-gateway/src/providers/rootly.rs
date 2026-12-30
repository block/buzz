//! Rootly signs `t` followed directly by the raw body (no separator) with
//! HMAC-SHA256 and sends `X-Rootly-Signature: t=<unix seconds>,v1=<hex>`.
//! Rootly has no delivery-id header; the envelope's `event.id` identifies a
//! delivery and is repeated on retries.
use super::{
    header_str, matching_secret, valid_delivery_id, valid_event_type, ProviderAdapter,
    SecretPolicy, VerificationSecret, Verified, VerifyError,
};
use crate::store::Provider;
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};

const SIGNATURE_HEADER: &str = "x-rootly-signature";

/// Smallest freshness window applied to Rootly deliveries, whatever the
/// gateway-wide tolerance is.
///
/// Rootly retries a failed delivery after 15 seconds, 1 minute and 5 minutes
/// (about 6 minutes after the first attempt at most), and its documentation does
/// not say whether a retry is re-signed with a new `t`. If it is not, the last
/// retry arrives with a `t` that is already about 6 minutes old, plus whatever
/// time the gateway or its upstream spent unavailable. The gateway-wide
/// default of 5 minutes would reject exactly those retries, so Rootly gets 15
/// minutes: the longest retry delay with margin for clock skew and a slow
/// recovery, while still bounding how long a captured request stays usable.
/// Replays inside the window are stopped by `event.id` deduplication.
const MIN_TOLERANCE: Duration = Duration::minutes(15);

/// Rootly adapter: delivery id from `event.id`, type from `event.type`.
pub struct Rootly;

impl ProviderAdapter for Rootly {
    fn provider(&self) -> Provider {
        Provider::Rootly
    }

    /// Rootly generates the signing secret when the endpoint is created and shows it
    /// once, so the owner adds it after the delivery URL exists.
    fn secret_policy(&self) -> SecretPolicy {
        SecretPolicy::Optional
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
                "t" | "v1" => return Err(VerifyError::MalformedHeaders),
                // Tolerate parameters a future Rootly version might add; only `t` and `v1`
                // are signed and verified here.
                _ => {}
            }
        }
        let timestamp = timestamp.ok_or(VerifyError::MalformedHeaders)?;
        if timestamp.is_empty() || !timestamp.bytes().all(|b| b.is_ascii_digit()) {
            return Err(VerifyError::MalformedHeaders);
        }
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
        let mut message = Vec::with_capacity(timestamp.len() + body.len());
        message.extend_from_slice(timestamp.as_bytes());
        message.extend_from_slice(body);
        let secret_id =
            matching_secret(secrets, &message, &[signature]).ok_or(VerifyError::BadSignature)?;
        if now.signed_duration_since(signed_at).abs() > tolerance.max(MIN_TOLERANCE) {
            return Err(VerifyError::StaleTimestamp);
        }
        let payload: serde_json::Value =
            serde_json::from_slice(body).map_err(|_| VerifyError::UnsupportedEvent)?;
        let delivery_id = payload
            .pointer("/event/id")
            .and_then(|v| v.as_str())
            .filter(|id| valid_delivery_id(id))
            .ok_or(VerifyError::UnsupportedEvent)?;
        let event_type = payload
            .pointer("/event/type")
            .and_then(|v| v.as_str())
            .filter(|t| valid_event_type(t))
            .ok_or(VerifyError::UnsupportedEvent)?;
        Ok(Verified {
            delivery_id: delivery_id.to_owned(),
            event_type: event_type.to_owned(),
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
    use uuid::Uuid;

    const BODY: &[u8] = br#"{"event":{"id":"evt-1","type":"incident.created","issued_at":"2026-12-18T00:00:00Z"},"data":{"id":"inc-1"}}"#;

    fn signature(secret: &[u8], timestamp: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(timestamp.as_bytes());
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    fn header(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(SIGNATURE_HEADER, value.parse().unwrap());
        headers
    }

    fn signed(secret: &[u8], timestamp: i64, body: &[u8]) -> HeaderMap {
        let t = timestamp.to_string();
        header(&format!("t={t},v1={}", signature(secret, &t, body)))
    }

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }

    fn verify(
        headers: &HeaderMap,
        body: &[u8],
        secrets: &[&[u8]],
    ) -> Result<Verified, VerifyError> {
        let secrets = test_secrets(&secrets.iter().map(|s| s.to_vec()).collect::<Vec<_>>());
        Rootly.verify(headers, body, &secrets, now(), Duration::seconds(300))
    }

    #[test]
    fn matches_independently_generated_signature() {
        // Independently generated with:
        // printf '%s%s' 1700000000 "$BODY" | openssl dgst -sha256 -hmac example-secret
        let t = "1700000000";
        let expected = "b0423e32e66326affa2297d76ea4a03faf205bf93c1dcfd0525f460bd6d12cff";
        assert_eq!(expected, signature(b"example-secret", t, BODY));
        let headers = header(&format!("t={t},v1={expected}"));
        let verified = verify(&headers, BODY, &[b"example-secret"]).unwrap();
        assert_eq!(verified.delivery_id, "evt-1");
        assert_eq!(verified.event_type, "incident.created");
        assert_eq!(verified.secret_id, Uuid::from_u128(1));
    }

    #[test]
    fn signature_has_no_separator_between_timestamp_and_body() {
        let t = "1700000000";
        let mut mac = Hmac::<Sha256>::new_from_slice(b"example-secret").unwrap();
        mac.update(format!("{t}.").as_bytes());
        mac.update(BODY);
        let dotted = hex::encode(mac.finalize().into_bytes());
        let headers = header(&format!("t={t},v1={dotted}"));
        assert_eq!(
            verify(&headers, BODY, &[b"example-secret"]).unwrap_err(),
            VerifyError::BadSignature
        );
    }

    #[test]
    fn wrong_secret_body_or_timestamp_is_rejected() {
        let headers = signed(b"other", now().timestamp(), BODY);
        assert_eq!(
            verify(&headers, BODY, &[b"example-secret"]).unwrap_err(),
            VerifyError::BadSignature
        );
        let headers = signed(b"example-secret", now().timestamp(), BODY);
        assert_eq!(
            verify(&headers, b"{}", &[b"example-secret"]).unwrap_err(),
            VerifyError::BadSignature
        );
        // The timestamp is signed: altering `t` while keeping `v1` fails.
        let t = now().timestamp();
        let forged = header(&format!(
            "t={},v1={}",
            t + 1,
            signature(b"example-secret", &t.to_string(), BODY)
        ));
        assert_eq!(
            verify(&forged, BODY, &[b"example-secret"]).unwrap_err(),
            VerifyError::BadSignature
        );
    }

    #[test]
    fn retired_secret_is_accepted_and_reported() {
        let headers = signed(b"old", now().timestamp(), BODY);
        let verified = verify(&headers, BODY, &[b"new", b"old"]).unwrap();
        assert_eq!(verified.secret_id, Uuid::from_u128(2));
        let headers = signed(b"new", now().timestamp(), BODY);
        let verified = verify(&headers, BODY, &[b"new", b"old"]).unwrap();
        assert_eq!(verified.secret_id, Uuid::from_u128(1));
    }

    #[test]
    fn freshness_window_is_at_least_fifteen_minutes_and_inclusive() {
        let window = MIN_TOLERANCE.num_seconds();
        for delta in [-window - 1, -window, -360, 0, 360, window, window + 1] {
            let headers = signed(b"s", now().timestamp() + delta, BODY);
            let result = verify(&headers, BODY, &[b"s"]);
            if delta.abs() <= window {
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
    fn stale_and_future_timestamps_are_rejected() {
        for delta in [-3_600, 3_600, -86_400] {
            let headers = signed(b"s", now().timestamp() + delta, BODY);
            assert_eq!(
                verify(&headers, BODY, &[b"s"]).unwrap_err(),
                VerifyError::StaleTimestamp,
                "delta {delta}"
            );
        }
    }

    #[test]
    fn a_wider_gateway_tolerance_is_honoured() {
        let secrets = test_secrets(&[b"s".to_vec()]);
        let headers = signed(b"s", now().timestamp() - 1_800, BODY);
        let verify_with = |tolerance| Rootly.verify(&headers, BODY, &secrets, now(), tolerance);
        assert_eq!(
            verify_with(Duration::seconds(300)).unwrap_err(),
            VerifyError::StaleTimestamp
        );
        assert!(verify_with(Duration::seconds(3_600)).is_ok());
    }

    #[test]
    fn missing_header_is_classified() {
        assert_eq!(
            verify(&HeaderMap::new(), BODY, &[b"s"]).unwrap_err(),
            VerifyError::MissingSignature
        );
    }

    #[test]
    fn garbled_headers_are_malformed() {
        let good = "a".repeat(64);
        let malformed = [
            "".to_owned(),
            "t".to_owned(),
            "garbage".to_owned(),
            format!("v1={good}"),
            "t=1700000000".to_owned(),
            format!("t=,v1={good}"),
            format!("t=abc,v1={good}"),
            format!("t=-1,v1={good}"),
            format!("t=+1700000000,v1={good}"),
            format!("t=1700000000.5,v1={good}"),
            format!("t=99999999999999999999,v1={good}"),
            format!("t=9223372036854775807,v1={good}"),
            format!("t=1700000000,t=1700000000,v1={good}"),
            format!("t=1700000000,v1={good},v1={good}"),
            "t=1700000000,v1=".to_owned(),
            "t=1700000000,v1=ab".to_owned(),
            format!("t=1700000000,v1={}", "z".repeat(64)),
            format!("t=1700000000,v1={}", "g".repeat(64)),
            format!("t=1700000000,v1={good}aa"),
        ];
        for value in malformed {
            assert_eq!(
                verify(&header(&value), BODY, &[b"s"]).unwrap_err(),
                VerifyError::MalformedHeaders,
                "{value}"
            );
        }
    }

    #[test]
    fn header_parameter_order_whitespace_and_extra_parameters_are_tolerated() {
        let t = now().timestamp().to_string();
        let sig = signature(b"s", &t, BODY);
        for value in [
            format!("v1={sig},t={t}"),
            format!("t={t}, v1={sig}"),
            format!("t={t},v1={sig},v2=ignored"),
        ] {
            assert!(verify(&header(&value), BODY, &[b"s"]).is_ok(), "{value}");
        }
    }

    #[test]
    fn authenticated_body_requires_event_id_and_type() {
        for body in [
            &b"not json"[..],
            b"{}",
            br#"{"event":{"type":"incident.created"}}"#,
            br#"{"event":{"id":"evt-1"}}"#,
            br#"{"event":{"id":"","type":"incident.created"}}"#,
            br#"{"event":{"id":42,"type":"incident.created"}}"#,
            br#"{"event":{"id":"evt 1","type":"incident.created"}}"#,
            br#"{"event":{"id":"evt-1","type":""}}"#,
            br#"{"event":{"id":"evt-1","type":7}}"#,
            br#"{"event":{"id":"evt-1","type":"Incident.Created"}}"#,
            br#"{"event":{"id":"evt-1","type":"incident created"}}"#,
            br#"{"id":"evt-1","type":"incident.created"}"#,
        ] {
            let headers = signed(b"s", now().timestamp(), body);
            assert_eq!(
                verify(&headers, body, &[b"s"]).unwrap_err(),
                VerifyError::UnsupportedEvent,
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn documented_event_types_are_accepted() {
        for event_type in [
            "incident.in_triage",
            "incident.scheduled.created",
            "incident_post_mortem.published",
            "genius_workflow_run.canceled",
        ] {
            let body = format!(r#"{{"event":{{"id":"e","type":"{event_type}"}}}}"#);
            let headers = signed(b"s", now().timestamp(), body.as_bytes());
            let verified = verify(&headers, body.as_bytes(), &[b"s"]).unwrap();
            assert_eq!(verified.event_type, event_type);
        }
    }
}
