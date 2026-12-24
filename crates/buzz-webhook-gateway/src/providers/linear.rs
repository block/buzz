//! Linear signs the raw body with HMAC-SHA256 and sends the hex digest, with
//! no prefix, in `Linear-Signature`. The signed body carries
//! `webhookTimestamp` in Unix milliseconds, which bounds replays; dedupe on
//! `Linear-Delivery` covers retries inside that window.
use super::{
    header_str, matching_secret, valid_delivery_id, valid_event_type, ProviderAdapter,
    SecretPolicy, VerificationSecret, Verified, VerifyError,
};
use crate::store::Provider;
use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};

const SIGNATURE_HEADER: &str = "linear-signature";
const DELIVERY_HEADER: &str = "linear-delivery";
const EVENT_HEADER: &str = "linear-event";
const MAX_NAME_BYTES: usize = 64;

/// Linear adapter: delivery id from `Linear-Delivery`, event type from
/// `Linear-Event` plus the body's `action`, both lowercased, for example
/// `issue.update` or `projectupdate.create`.
pub struct Linear;

impl ProviderAdapter for Linear {
    fn provider(&self) -> Provider {
        Provider::Linear
    }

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
        let signature =
            header_str(headers, SIGNATURE_HEADER).ok_or(VerifyError::MissingSignature)?;
        let signature = hex::decode(signature.trim()).map_err(|_| VerifyError::MalformedHeaders)?;
        if signature.len() != 32 {
            return Err(VerifyError::MalformedHeaders);
        }
        let delivery_id =
            header_str(headers, DELIVERY_HEADER).ok_or(VerifyError::MalformedHeaders)?;
        if !valid_delivery_id(delivery_id) {
            return Err(VerifyError::MalformedHeaders);
        }
        let event = header_str(headers, EVENT_HEADER)
            .and_then(name)
            .ok_or(VerifyError::MalformedHeaders)?;
        let secret_id =
            matching_secret(secrets, body, &[signature]).ok_or(VerifyError::BadSignature)?;

        let payload: serde_json::Value =
            serde_json::from_slice(body).map_err(|_| VerifyError::UnsupportedEvent)?;
        let sent_at = payload
            .get("webhookTimestamp")
            .and_then(|v| v.as_i64())
            .and_then(DateTime::from_timestamp_millis)
            .ok_or(VerifyError::UnsupportedEvent)?;
        if now.signed_duration_since(sent_at).abs() > tolerance {
            return Err(VerifyError::StaleTimestamp);
        }
        let action = payload
            .get("action")
            .and_then(|v| v.as_str())
            .and_then(name)
            .ok_or(VerifyError::UnsupportedEvent)?;
        let event_type = format!("{event}.{action}");
        if !valid_event_type(&event_type) {
            return Err(VerifyError::UnsupportedEvent);
        }
        Ok(Verified {
            delivery_id: delivery_id.to_owned(),
            event_type,
            secret_id,
        })
    }
}

/// Linear names resources and actions in camel case (`ProjectUpdate`,
/// `highRisk`); event types use them lowercased.
fn name(value: &str) -> Option<String> {
    (!value.is_empty()
        && value.len() <= MAX_NAME_BYTES
        && value.bytes().all(|b| b.is_ascii_alphanumeric()))
    .then(|| value.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    const DELIVERY: &str = "234d1a4e-b617-4388-90fe-adc3633d6b72";
    const SENT_AT_MS: i64 = 1_700_000_000_123;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp_millis(SENT_AT_MS).unwrap()
    }

    fn sign(secret: &[u8], body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        hex::encode(mac.finalize().into_bytes())
    }

    fn body(event: &str, action: &str, sent_at_ms: i64) -> Vec<u8> {
        serde_json::json!({
            "action": action,
            "type": event,
            "data": {"id": "issue-1", "identifier": "ENG-142", "title": "Fix login redirect loop"},
            "url": "https://linear.app/example/issue/ENG-142",
            "webhookTimestamp": sent_at_ms,
        })
        .to_string()
        .into_bytes()
    }

    fn headers(signature: &str, delivery: &str, event: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(SIGNATURE_HEADER, signature.parse().unwrap());
        h.insert(DELIVERY_HEADER, delivery.parse().unwrap());
        h.insert(EVENT_HEADER, event.parse().unwrap());
        h
    }

    fn verify_at(
        h: &HeaderMap,
        body: &[u8],
        secrets: &[Vec<u8>],
        now: DateTime<Utc>,
    ) -> Result<Verified, VerifyError> {
        Linear.verify(
            h,
            body,
            &super::super::test_secrets(secrets),
            now,
            Duration::seconds(300),
        )
    }

    fn verify(h: &HeaderMap, body: &[u8], secrets: &[Vec<u8>]) -> Result<Verified, VerifyError> {
        verify_at(h, body, secrets, now())
    }

    #[test]
    fn any_active_secret_verifies_and_names_the_event_from_resource_and_action() {
        let old = b"old-secret".to_vec();
        let new = b"new-secret".to_vec();
        let payload = body("Issue", "update", SENT_AT_MS);
        let h = headers(&sign(&old, &payload), DELIVERY, "Issue");
        let verified = verify(&h, &payload, &[new.clone(), old.clone()]).unwrap();
        assert_eq!(verified.secret_id, uuid::Uuid::from_u128(2));
        assert_eq!(verified.event_type, "issue.update");
        assert_eq!(verified.delivery_id, DELIVERY);

        assert_eq!(
            verify(&h, &payload, &[new]).unwrap_err(),
            VerifyError::BadSignature
        );
        let tampered = body("Issue", "remove", SENT_AT_MS);
        assert_eq!(
            verify(&h, &tampered, &[old]).unwrap_err(),
            VerifyError::BadSignature
        );
    }

    #[test]
    fn camel_case_resources_and_actions_are_lowercased() {
        let secret = b"s".to_vec();
        for (event, action, expected) in [
            ("ProjectUpdate", "create", "projectupdate.create"),
            ("IssueLabel", "remove", "issuelabel.remove"),
            ("IssueSLA", "highRisk", "issuesla.highrisk"),
        ] {
            let payload = body(event, action, SENT_AT_MS);
            let h = headers(&sign(&secret, &payload), DELIVERY, event);
            let verified = verify(&h, &payload, std::slice::from_ref(&secret)).unwrap();
            assert_eq!(verified.event_type, expected);
        }
    }

    #[test]
    fn deliveries_outside_the_tolerance_are_stale() {
        let secret = b"s".to_vec();
        let payload = body("Issue", "create", SENT_AT_MS);
        let h = headers(&sign(&secret, &payload), DELIVERY, "Issue");
        for offset in [Duration::seconds(300), Duration::seconds(-300)] {
            assert!(verify_at(&h, &payload, std::slice::from_ref(&secret), now() + offset).is_ok());
        }
        for offset in [Duration::seconds(301), Duration::seconds(-301)] {
            assert_eq!(
                verify_at(&h, &payload, std::slice::from_ref(&secret), now() + offset).unwrap_err(),
                VerifyError::StaleTimestamp
            );
        }
    }

    #[test]
    fn malformed_headers_are_classified() {
        let secret = b"s".to_vec();
        let payload = body("Issue", "create", SENT_AT_MS);
        let good = sign(&secret, &payload);
        let check = |h: HeaderMap| verify(&h, &payload, std::slice::from_ref(&secret));

        let mut missing = headers(&good, DELIVERY, "Issue");
        missing.remove(SIGNATURE_HEADER);
        assert_eq!(check(missing).unwrap_err(), VerifyError::MissingSignature);
        for signature in [
            format!("sha256={good}"),
            "zz".to_owned(),
            good[..62].to_owned(),
        ] {
            assert_eq!(
                check(headers(&signature, DELIVERY, "Issue")).unwrap_err(),
                VerifyError::MalformedHeaders
            );
        }
        let mut no_delivery = headers(&good, DELIVERY, "Issue");
        no_delivery.remove(DELIVERY_HEADER);
        assert_eq!(
            check(no_delivery).unwrap_err(),
            VerifyError::MalformedHeaders
        );
        assert_eq!(
            check(headers(&good, "", "Issue")).unwrap_err(),
            VerifyError::MalformedHeaders
        );
        let mut no_event = headers(&good, DELIVERY, "Issue");
        no_event.remove(EVENT_HEADER);
        assert_eq!(check(no_event).unwrap_err(), VerifyError::MalformedHeaders);
        for event in ["", "Project Update", "issue.update"] {
            assert_eq!(
                check(headers(&good, DELIVERY, event)).unwrap_err(),
                VerifyError::MalformedHeaders
            );
        }
    }

    #[test]
    fn signed_bodies_without_a_usable_action_or_timestamp_are_unsupported() {
        let secret = b"s".to_vec();
        let check = |payload: &[u8]| {
            let h = headers(&sign(&secret, payload), DELIVERY, "Issue");
            verify(&h, payload, std::slice::from_ref(&secret))
        };
        for payload in [
            br#"not json"#.to_vec(),
            br#"{"action":"create"}"#.to_vec(),
            br#"{"action":"create","webhookTimestamp":"1700000000123"}"#.to_vec(),
            format!(r#"{{"webhookTimestamp":{SENT_AT_MS}}}"#).into_bytes(),
            format!(r#"{{"action":"set state","webhookTimestamp":{SENT_AT_MS}}}"#).into_bytes(),
            format!(r#"{{"action":7,"webhookTimestamp":{SENT_AT_MS}}}"#).into_bytes(),
        ] {
            assert_eq!(check(&payload).unwrap_err(), VerifyError::UnsupportedEvent);
        }
    }
}
