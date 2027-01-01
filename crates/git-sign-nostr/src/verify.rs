//! Verify NIP-GS signatures without git, config, clock or environment.
//!
//! The result depends only on the bytes given, so a caller may cache it by
//! object id. Deciding whether a verified signer is trusted, eligible or
//! allowed is the caller's job: this module only says who signed.
//!
//! ```text
//! verify_commit(object) ─► split like git ─► parse(signature) ─► verify(payload)
//! ```

use std::fmt;

use base64::Engine as _;
use nostr::secp256k1::{schnorr, Message};
use nostr::{PublicKey, SECP256K1};

use super::{
    build_envelope, compute_signing_hash, enforce_conditions, extract_pk_best_effort,
    has_non_string_whitespace, parse_armor, parse_envelope, verify_oa, Envelope, MAX_BASE64_LINE,
    MAX_JSON_DECODED, MAX_PAYLOAD, MAX_SIG_FILE,
};

/// A signature that verified over its payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    /// The signer's x-only public key.
    pub signer: PublicKey,
    /// The signing time the signer claims. The signer chooses it.
    pub t: u64,
    /// The NIP-OA owner attestation, if the envelope carries one. It never
    /// affects whether the signature itself verified.
    pub owner: Option<Owner>,
}

/// A NIP-OA owner attestation and whether it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    /// The owner's public key.
    pub key: PublicKey,
    /// The NIP-OA conditions string, possibly empty.
    pub conditions: String,
    /// Whether the attestation verifies and its time conditions hold.
    pub status: OwnerStatus,
}

/// Result of checking the owner attestation independently of the commit signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerStatus {
    /// The owner signed this signer's key and the time conditions hold.
    Valid,
    /// The owner's signature over the signer's key does not verify.
    InvalidSignature(&'static str),
    /// The owner's signature verifies but `t` breaks a `created_at` clause.
    ConditionsViolated(String),
}

/// Why a signature was not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// The commit carries no `gpgsig` header.
    Unsigned,
    /// The signature could not be processed (git's ERRSIG). This covers
    /// signatures of other formats, such as PGP or SSH.
    Malformed { pk: Option<String>, reason: String },
    /// The signature is well formed and does not verify (git's BADSIG).
    BadSignature { pk: String },
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rejection::Unsigned => f.write_str("commit is not signed"),
            Rejection::Malformed { reason, .. } => f.write_str(reason),
            Rejection::BadSignature { .. } => f.write_str("BIP-340 signature verification failed"),
        }
    }
}

impl std::error::Error for Rejection {}

/// A parsed, canonical NIP-GS envelope that has not been checked against a
/// payload yet.
#[derive(Debug)]
pub struct Signature(Envelope);

impl Signature {
    /// The public key the envelope claims, 64 lowercase hex characters.
    pub fn pk(&self) -> &str {
        &self.0.pk
    }

    /// Check the signature over `payload`, the bytes git signed.
    pub fn verify(&self, payload: &[u8]) -> Result<Verified, Rejection> {
        let envelope = &self.0;
        let malformed = |reason: &str| Rejection::Malformed {
            pk: Some(envelope.pk.clone()),
            reason: reason.to_string(),
        };
        if payload.len() > MAX_PAYLOAD {
            return Err(malformed(&format!(
                "payload exceeds {} MB limit",
                MAX_PAYLOAD / (1024 * 1024)
            )));
        }
        let pk = PublicKey::from_hex(&envelope.pk)
            .map_err(|e| malformed(&format!("pk is not a valid BIP-340 public key: {e}")))?;
        let hash = compute_signing_hash(envelope.t, envelope.oa.as_ref(), payload);
        let message = Message::from_digest(hash);
        let sig_bytes =
            hex::decode(&envelope.sig).map_err(|_| malformed("invalid signature hex"))?;
        let sig = schnorr::Signature::from_slice(&sig_bytes)
            .map_err(|_| malformed("invalid BIP-340 signature"))?;
        let xonly = pk
            .xonly()
            .map_err(|_| malformed("invalid public key xonly conversion"))?;
        if SECP256K1.verify_schnorr(&sig, &message, &xonly).is_err() {
            return Err(Rejection::BadSignature {
                pk: envelope.pk.clone(),
            });
        }

        let owner = match &envelope.oa {
            None => None,
            Some(oa) => Some(Owner {
                key: PublicKey::from_hex(&oa.0)
                    .map_err(|e| malformed(&format!("oa[0] is not a valid BIP-340 key: {e}")))?,
                conditions: oa.1.clone(),
                status: match verify_oa(&envelope.pk, oa) {
                    Err(why) => OwnerStatus::InvalidSignature(why),
                    Ok(()) => match enforce_conditions(&oa.1, envelope.t) {
                        Err(msg) => OwnerStatus::ConditionsViolated(msg),
                        Ok(()) => OwnerStatus::Valid,
                    },
                },
            }),
        };
        Ok(Verified {
            signer: pk,
            t: envelope.t,
            owner,
        })
    }
}

/// Parse an armored NIP-GS signature, enforcing every format rule NIP-GS
/// sets: armor, size bounds, UTF-8, compact canonical JSON and field
/// constraints.
pub fn parse(armored: &[u8]) -> Result<Signature, Rejection> {
    let malformed = |pk: Option<String>, reason: String| Rejection::Malformed { pk, reason };
    if armored.len() > MAX_SIG_FILE {
        return Err(malformed(
            None,
            format!("signature exceeds {MAX_SIG_FILE} byte limit"),
        ));
    }
    let armored = std::str::from_utf8(armored)
        .map_err(|_| malformed(None, "signature is not valid UTF-8".to_string()))?;
    let b64 = parse_armor(armored).map_err(|e| malformed(None, e))?;
    if b64.len() > MAX_BASE64_LINE {
        return Err(malformed(
            None,
            format!("base64 line exceeds {MAX_BASE64_LINE} bytes"),
        ));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .map_err(|e| malformed(None, format!("invalid base64: {e}")))?;
    if decoded.len() > MAX_JSON_DECODED {
        return Err(malformed(
            None,
            format!("decoded JSON exceeds {MAX_JSON_DECODED} bytes"),
        ));
    }
    let json = std::str::from_utf8(&decoded)
        .map_err(|_| malformed(None, "decoded bytes are not valid UTF-8".to_string()))?;
    let early_pk = extract_pk_best_effort(json);
    if has_non_string_whitespace(json) {
        return Err(malformed(
            early_pk,
            "JSON contains whitespace outside string values".to_string(),
        ));
    }
    let envelope = parse_envelope(json).map_err(|e| malformed(early_pk, e))?;
    // Exactly one byte sequence is valid for a given set of field values.
    let canonical = build_envelope(
        &envelope.pk,
        &envelope.sig,
        envelope.t,
        envelope.oa.as_ref(),
    );
    if canonical != json {
        return Err(malformed(
            Some(envelope.pk),
            "JSON is not in canonical form".to_string(),
        ));
    }
    Ok(Signature(envelope))
}

/// Verify a commit object: the raw bytes `git cat-file commit <oid>` prints.
///
/// The signed payload and the signature are split out the way git's
/// `parse_buffer_signed_by_header` does for a SHA-1 repository: the
/// `gpgsig` header and its continuation lines are the signature, and every
/// other `gpgsig*` header is dropped from the payload. Two `gpgsig` headers
/// join into one signature, which then fails the armor check.
pub fn verify_commit(object: &[u8]) -> Result<Verified, Rejection> {
    if object.len() > MAX_PAYLOAD {
        return Err(Rejection::Malformed {
            pk: None,
            reason: format!("object exceeds {} MB limit", MAX_PAYLOAD / (1024 * 1024)),
        });
    }
    let (payload, signature) = split_commit(object).ok_or(Rejection::Unsigned)?;
    parse(&signature)?.verify(&payload)
}

/// Split a commit object into (payload, signature), or `None` when it has no
/// `gpgsig` header. A port of git's `parse_buffer_signed_by_header`.
fn split_commit(object: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    const HEADER: &[u8] = b"gpgsig ";
    let mut payload = Vec::with_capacity(object.len());
    let mut signature = Vec::new();
    let (mut in_signature, mut saw_signature, mut other_signature) = (false, false, false);
    let mut start = 0;
    while start < object.len() {
        let mut end = object[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(object.len(), |i| start + i + 1);
        let line = &object[start..end];
        let sig = if in_signature && line[0] == b' ' {
            Some(&line[1..])
        } else if let Some(value) = line.strip_prefix(HEADER) {
            other_signature = false;
            Some(value)
        } else {
            if line.starts_with(b"gpgsig") {
                other_signature = true;
            } else if other_signature && line[0] != b' ' {
                other_signature = false;
            }
            None
        };
        if let Some(sig) = sig {
            signature.extend_from_slice(sig);
            saw_signature = true;
            in_signature = true;
        } else {
            if line[0] == b'\n' {
                // The header ends; the message is payload byte for byte.
                end = object.len();
            }
            if !other_signature {
                payload.extend_from_slice(&object[start..end]);
            }
            in_signature = false;
        }
        start = end;
    }
    saw_signature.then_some((payload, signature))
}

#[cfg(test)]
mod tests;
