//! Standard Webhooks signs the delivery ID, timestamp and original body bytes.
use super::{
    valid_delivery_id, valid_event_type, ProviderAdapter, SecretPolicy, Verified, VerifyError,
};
use crate::store::Provider;
use axum::http::HeaderMap;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

pub(super) struct FirstPartyHmac;

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, VerifyError> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .map(|v| v.to_str())
        .transpose()
        .map_err(|_| VerifyError::MalformedHeaders)?;
    if values.next().is_some() {
        return Err(VerifyError::MalformedHeaders);
    }
    Ok(value)
}

impl ProviderAdapter for FirstPartyHmac {
    fn provider(&self) -> Provider {
        Provider::FirstPartyHmac
    }
    fn secret_policy(&self) -> SecretPolicy {
        SecretPolicy::Required
    }

    fn verify(
        &self,
        headers: &HeaderMap,
        body: &[u8],
        secrets: &[Vec<u8>],
        now: DateTime<Utc>,
        tolerance: Duration,
    ) -> Result<Verified, VerifyError> {
        let id = single(headers, "webhook-id")?
            .filter(|id| valid_delivery_id(id) && !id.contains('.'))
            .ok_or(VerifyError::MalformedHeaders)?;
        let timestamp =
            single(headers, "webhook-timestamp")?.ok_or(VerifyError::MalformedHeaders)?;
        let seconds: i64 = timestamp
            .parse()
            .map_err(|_| VerifyError::MalformedHeaders)?;
        if now.timestamp().abs_diff(seconds) > tolerance.num_seconds().unsigned_abs() {
            return Err(VerifyError::StaleTimestamp);
        }
        let header = single(headers, "webhook-signature")?.ok_or(VerifyError::MissingSignature)?;
        let signatures: Vec<[u8; 32]> = header
            .split_ascii_whitespace()
            .filter_map(|value| value.strip_prefix("v1,"))
            .filter_map(|value| STANDARD.decode(value).ok()?.try_into().ok())
            .collect();
        // Hash the body once per verifying secret, even during a dual-signature rotation.
        for secret in secrets {
            let mut mac =
                Hmac::<Sha256>::new_from_slice(secret).map_err(|_| VerifyError::BadSignature)?;
            mac.update(id.as_bytes());
            mac.update(b".");
            mac.update(timestamp.as_bytes());
            mac.update(b".");
            mac.update(body);
            if signatures
                .iter()
                .any(|sig| mac.clone().verify_slice(sig).is_ok())
            {
                let payload: serde_json::Value =
                    serde_json::from_slice(body).map_err(|_| VerifyError::UnsupportedEvent)?;
                let event_type = match payload.get("type") {
                    None => "delivery",
                    Some(value) => value
                        .as_str()
                        .filter(|name| valid_event_type(name))
                        .ok_or(VerifyError::UnsupportedEvent)?,
                };
                if single(headers, "webhook-event-type")?.is_some_and(|name| name != event_type) {
                    return Err(VerifyError::UnsupportedEvent);
                }
                return Ok(Verified {
                    delivery_id: id.to_owned(),
                    event_type: event_type.to_owned(),
                });
            }
        }
        Err(VerifyError::BadSignature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn verifies_exact_signed_bytes_and_checks_both_skew_boundaries() {
        let body = b"{ \"type\": \"build.passed\" }";
        let mut headers = HeaderMap::new();
        headers.insert("webhook-id", "message-123".parse().unwrap());
        headers.insert("webhook-timestamp", "1000".parse().unwrap());
        // Independent Standard Webhooks vector with the raw key [0x42; 32].
        headers.insert(
            "webhook-signature",
            "v1,MCA1uIDr9oWdi4s3qvcLWc0nE/koiNPf4W95ObjH8DY="
                .parse()
                .unwrap(),
        );
        let verify = |headers: &HeaderMap, body: &[u8], seconds| {
            FirstPartyHmac.verify(
                headers,
                body,
                &[vec![0x21; 32], vec![0x42; 32]],
                Utc.timestamp_opt(seconds, 0).unwrap(),
                Duration::seconds(300),
            )
        };
        for now in [700, 1300] {
            assert_eq!(
                verify(&headers, body, now).unwrap().event_type,
                "build.passed"
            );
        }
        for now in [699, 1301] {
            assert_eq!(
                verify(&headers, body, now),
                Err(VerifyError::StaleTimestamp)
            );
        }
        assert_eq!(
            verify(&headers, b"{}", 1000),
            Err(VerifyError::BadSignature)
        );
        headers.insert("webhook-event-type", "build.passed".parse().unwrap());
        assert_eq!(
            verify(&headers, body, 1000).unwrap().event_type,
            "build.passed"
        );
        headers.insert("webhook-event-type", "build.failed".parse().unwrap());
        assert_eq!(
            verify(&headers, body, 1000),
            Err(VerifyError::UnsupportedEvent)
        );
        headers.remove("webhook-event-type");
        headers.insert("webhook-id", "another-id".parse().unwrap());
        assert_eq!(verify(&headers, body, 1000), Err(VerifyError::BadSignature));
        headers.insert("webhook-id", "part.one".parse().unwrap());
        assert_eq!(
            verify(&headers, body, 1000),
            Err(VerifyError::MalformedHeaders)
        );
        headers.insert("webhook-id", "another-id".parse().unwrap());
        headers.append("webhook-id", "message-123".parse().unwrap());
        assert_eq!(
            verify(&headers, body, 1000),
            Err(VerifyError::MalformedHeaders)
        );
    }
}
