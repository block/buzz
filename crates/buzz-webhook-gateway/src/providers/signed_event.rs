//! Shared verification for providers that sign a JSON event envelope with v1 HMACs.
use super::{
    header_str, matching_secret, valid_delivery_id, valid_event_type, VerificationSecret, Verified, VerifyError,
};
use axum::http::HeaderMap;

const MAX_SIGNATURES: usize = 8;

fn signatures(header: &str) -> Result<Vec<Vec<u8>>, VerifyError> {
    let mut out = Vec::new();
    for part in header.split(',') {
        let hex_digest = part
            .trim()
            .strip_prefix("v1=")
            .ok_or(VerifyError::MalformedHeaders)?;
        let digest = hex::decode(hex_digest).map_err(|_| VerifyError::MalformedHeaders)?;
        if digest.len() != 32 {
            return Err(VerifyError::MalformedHeaders);
        }
        out.push(digest);
        if out.len() > MAX_SIGNATURES {
            return Err(VerifyError::MalformedHeaders);
        }
    }
    if out.is_empty() {
        return Err(VerifyError::MalformedHeaders);
    }
    Ok(out)
}

pub(super) fn verify(
    signature_header: &str,
    headers: &HeaderMap,
    body: &[u8],
    secrets: &[VerificationSecret],
) -> Result<Verified, VerifyError> {
    let header = header_str(headers, signature_header).ok_or(VerifyError::MissingSignature)?;
    let signatures = signatures(header)?;
    let secret_id = matching_secret(secrets, body, &signatures).ok_or(VerifyError::BadSignature)?;
    let payload: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| VerifyError::UnsupportedEvent)?;
    let event = payload.get("event").ok_or(VerifyError::UnsupportedEvent)?;
    let delivery_id = event
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|id| valid_delivery_id(id))
        .ok_or(VerifyError::UnsupportedEvent)?;
    let event_type = event
        .get("event_type")
        .and_then(|v| v.as_str())
        .filter(|t| valid_event_type(t))
        .ok_or(VerifyError::UnsupportedEvent)?;
    Ok(Verified {
        delivery_id: delivery_id.to_owned(),
        event_type: event_type.to_owned(),
        secret_id,
    })
}
