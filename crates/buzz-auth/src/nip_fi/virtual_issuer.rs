//! NIP-FI virtual issuer verification for self-authenticating `Client` keys
//! and NIP-OA delegated `Agent` keys.
//!
//! Each community has one explicit operator-managed allowlist of Nostr public
//! keys (off/empty by default, per-community only). A listed key can sign in
//! for itself (`ActorClass::Client`), and can vouch for its agents via a scoped
//! NIP-OA `auth` tag (`ActorClass::Agent`) — the same key works just like any
//! other principal, receiving its NIP-FI attestation from the relay's virtual
//! issuer for that community.
//!
//! Evidence is a short-lived, community-bound ephemeral Nostr event
//! (`kind:27236`) carried in `Nostr-Federated-Identity: Nostr <standard-base64>`.
//! Verification produces the same origin-sealed [`VerifiedAssertion`] that the
//! external-IdP JWT verifier produces, under a reserved per-community issuer
//! `urn:buzz:nip-fi:allowlist:<expected_aud>` that external JWT and command
//! policies cannot configure.
//!
//! Every rejection collapses to [`super::denial::DenialClass::EvidenceRejected`]
//! (HTTP `403`, Nostr `"restricted: evidence rejected"`), so disabled
//! communities, unlisted keys, untrusted owners, and invalid signatures are
//! externally indistinguishable.

use super::assertion::{ActorClass, RevalidationDependencies, VerifiedAssertion};
use super::config::{
    hash_field, AssertionPolicyId, TransportContractId, MAX_ASSERTION_AGE_SECONDS,
    MAX_SKEW_SECONDS, MAX_URI_LEN,
};
use super::verifier::{parse_unique_object, VerifierError};
use base64::Engine as _;
use chrono::{DateTime, TimeZone, Utc};
use nostr::hashes::sha256::Hash as Sha256Hash;
use nostr::hashes::Hash as _;
use nostr::secp256k1::schnorr::Signature;
use nostr::secp256k1::Message;
use nostr::{Event, EventBuilder, Keys, Kind, PublicKey, Tag, Timestamp, SECP256K1};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::str::FromStr;

/// Ephemeral Nostr event kind for NIP-FI virtual-issuer assertions.
///
/// Sits in the NIP-01 ephemeral range (`20000..=29999`) so relays never store
/// it, and is distinct from NIP-42 (`22242`), Blossom (`24242`), NIP-98
/// (`27235`), and kind `0` profile metadata.
pub const VIRTUAL_ISSUER_EVENT_KIND: u16 = 27236;

/// Header scheme carried in [`super::CLIENT_ATTACHED_HEADER`] for virtual
/// issuer assertions: `Nostr-Federated-Identity: Nostr <standard-base64>`.
pub const VIRTUAL_ISSUER_SCHEME: &str = "Nostr";

/// Reserved URN prefix for per-community virtual-issuer identities.
///
/// Reserved away from external JWT [`super::config::IssuerPolicy`] and
/// [`super::command::CommandIssuerPolicy`] configurations, so per-community
/// virtual issuers can never collide with or be impersonated by external
/// issuers.
pub const VIRTUAL_ISSUER_PREFIX: &str = "urn:buzz:nip-fi:allowlist:";

/// Default maximum clock skew for virtual-issuer event `created_at` checks, in
/// seconds.
pub const DEFAULT_VIRTUAL_SKEW_SECONDS: u64 = 60;

/// Default maximum age for virtual-issuer assertions, in seconds (5 minutes).
pub const DEFAULT_VIRTUAL_MAX_ASSERTION_AGE_SECONDS: u64 = 300;

/// Maximum decoded UTF-8 JSON size of a virtual-issuer event, in bytes.
pub const MAX_VIRTUAL_EVENT_BYTES: usize = 16 * 1024;

/// Maximum standard-base64 carrier length corresponding to
/// [`MAX_VIRTUAL_EVENT_BYTES`], enforced before base64 decoding.
const MAX_VIRTUAL_EVENT_B64_BYTES: usize = MAX_VIRTUAL_EVENT_BYTES.div_ceil(3) * 4;

/// Maximum length of a NIP-OA `conditions` string in an `auth` tag, in bytes.
const MAX_DELEGATION_CONDITIONS_BYTES: usize = 1024;

/// Compiled virtual-issuer verifier contract version folded into
/// [`VirtualIssuerPolicy::assertion_policy_id`].
const VIRTUAL_VERIFIER_CONTRACT_VERSION: u32 = 1;

/// Maximum Unix timestamp representable by NIP-OA `created_at` conditions
/// (`0..=4294967295`, per `docs/nips/NIP-OA.md`).
const NIP_OA_MAX_TIMESTAMP: u64 = u32::MAX as u64;

/// Maximum Nostr event kind representable by NIP-OA `kind=` conditions
/// (`0..=65535`, per `docs/nips/NIP-OA.md`).
const NIP_OA_MAX_KIND: u64 = u16::MAX as u64;

/// Canonical per-community virtual issuer identifier for `expected_aud`.
pub fn virtual_issuer_id(expected_aud: &str) -> String {
    format!("{VIRTUAL_ISSUER_PREFIX}{expected_aud}")
}

/// Returns `true` if `issuer` uses the reserved NIP-FI virtual-issuer
/// namespace.
pub fn is_virtual_issuer(issuer: &str) -> bool {
    issuer.starts_with(VIRTUAL_ISSUER_PREFIX)
}

/// Parse the canonical community audience from a virtual-issuer identifier
/// (`urn:buzz:nip-fi:allowlist:<expected_aud>`), returning `None` for any
/// non-virtual issuer or an empty audience suffix.
pub fn virtual_issuer_audience(issuer: &str) -> Option<&str> {
    issuer
        .strip_prefix(VIRTUAL_ISSUER_PREFIX)
        .filter(|aud| !aud.is_empty())
}

/// Why a [`VirtualIssuerPolicy`] could not be constructed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VirtualIssuerPolicyError {
    /// The expected community audience was empty.
    #[error("empty expected audience")]
    EmptyAudience,
    /// The expected community audience exceeded the length bound or contained
    /// ASCII whitespace.
    #[error("invalid expected audience")]
    InvalidAudience,
    /// Clock skew exceeded the maximum allowed bound.
    #[error("skew exceeds maximum bound")]
    InvalidSkew,
    /// Maximum assertion age was zero or exceeded the maximum allowed bound.
    #[error("maximum assertion age out of bounds")]
    InvalidMaxAge,
}

/// Effective per-community trust scope for the NIP-FI virtual issuer.
///
/// One explicit allowlist per community:
/// - With no `auth` tag, the event signer must be in `allowed_keys`
///   (`ActorClass::Client`, `owner = None`).
/// - With a valid scoped NIP-OA `auth` tag, the attested owner must be in
///   `allowed_keys` (`ActorClass::Agent`, `owner = Some(owner)`), and the agent
///   key itself need not be listed.
///
/// An empty `allowed_keys` set disables the virtual issuer for this community:
/// every event rejects with [`VerifierError::UnknownIssuer`]
/// (`403 evidence_rejected`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualIssuerPolicy {
    expected_aud: String,
    allowed_keys: BTreeSet<PublicKey>,
    skew_seconds: u64,
    maximum_assertion_age_seconds: u64,
}

impl VirtualIssuerPolicy {
    /// Construct a policy for `expected_aud` with default time bounds
    /// ([`DEFAULT_VIRTUAL_SKEW_SECONDS`] and
    /// [`DEFAULT_VIRTUAL_MAX_ASSERTION_AGE_SECONDS`]).
    pub fn new(
        expected_aud: String,
        allowed_keys: impl IntoIterator<Item = PublicKey>,
    ) -> Result<Self, VirtualIssuerPolicyError> {
        if expected_aud.is_empty() {
            return Err(VirtualIssuerPolicyError::EmptyAudience);
        }
        if expected_aud.len() > MAX_URI_LEN || expected_aud.bytes().any(|b| b.is_ascii_whitespace())
        {
            return Err(VirtualIssuerPolicyError::InvalidAudience);
        }
        Ok(Self {
            expected_aud,
            allowed_keys: allowed_keys.into_iter().collect(),
            skew_seconds: DEFAULT_VIRTUAL_SKEW_SECONDS,
            maximum_assertion_age_seconds: DEFAULT_VIRTUAL_MAX_ASSERTION_AGE_SECONDS,
        })
    }

    /// Override clock skew and maximum assertion age bounds.
    pub fn with_time_bounds(
        mut self,
        skew_seconds: u64,
        maximum_assertion_age_seconds: u64,
    ) -> Result<Self, VirtualIssuerPolicyError> {
        if skew_seconds > MAX_SKEW_SECONDS {
            return Err(VirtualIssuerPolicyError::InvalidSkew);
        }
        if maximum_assertion_age_seconds == 0
            || maximum_assertion_age_seconds > MAX_ASSERTION_AGE_SECONDS
        {
            return Err(VirtualIssuerPolicyError::InvalidMaxAge);
        }
        self.skew_seconds = skew_seconds;
        self.maximum_assertion_age_seconds = maximum_assertion_age_seconds;
        Ok(self)
    }

    /// The exact canonical community audience (`aud`) required on events.
    pub fn expected_aud(&self) -> &str {
        &self.expected_aud
    }

    /// The synthetic per-community issuer identifier
    /// (`urn:buzz:nip-fi:allowlist:<expected_aud>`).
    pub fn issuer_id(&self) -> String {
        virtual_issuer_id(&self.expected_aud)
    }

    /// The community's allowlisted keys.
    pub const fn allowed_keys(&self) -> &BTreeSet<PublicKey> {
        &self.allowed_keys
    }

    /// Whether `pubkey` is in this community's allowlist (eligible to sign in
    /// for itself as `Client` or vouch for its `Agent`s via scoped NIP-OA).
    pub fn trusts(&self, pubkey: &PublicKey) -> bool {
        self.allowed_keys.contains(pubkey)
    }

    /// Whether any key is allowlisted for this community.
    pub fn is_enabled(&self) -> bool {
        !self.allowed_keys.is_empty()
    }

    /// Configured clock skew in seconds.
    pub const fn skew_seconds(&self) -> u64 {
        self.skew_seconds
    }

    /// Configured maximum assertion age in seconds.
    pub const fn maximum_assertion_age_seconds(&self) -> u64 {
        self.maximum_assertion_age_seconds
    }

    /// Deterministic semantic policy identity for this virtual issuer contract
    /// and community audience.
    ///
    /// Excludes the mutable `allowed_keys` set, matching NIP-FI's rule that
    /// key-set rotation does not alter policy lineage.
    pub fn assertion_policy_id(&self) -> AssertionPolicyId {
        let mut hasher = Sha256::new();
        hasher.update(b"buzz:nip-fi:virtual-issuer-policy:v1\0");
        hasher.update(VIRTUAL_VERIFIER_CONTRACT_VERSION.to_be_bytes());
        hasher.update(VIRTUAL_ISSUER_EVENT_KIND.to_be_bytes());
        hasher.update((MAX_VIRTUAL_EVENT_BYTES as u64).to_be_bytes());
        hash_field(&mut hasher, VIRTUAL_ISSUER_PREFIX.as_bytes());
        hash_field(&mut hasher, self.expected_aud.as_bytes());
        hasher.update(self.skew_seconds.to_be_bytes());
        hasher.update(self.maximum_assertion_age_seconds.to_be_bytes());
        AssertionPolicyId::from_digest(hasher.finalize().into())
    }
}

/// Verify a base64-encoded NIP-FI virtual-issuer event against `policy` at the
/// current wall-clock time (`Utc::now()`).
///
/// `encoded_b64` is the standard RFC 4648 base64 payload after the `"Nostr "`
/// prefix of the `Nostr-Federated-Identity` header.
pub fn verify_virtual_issuer_event(
    encoded_b64: &str,
    policy: &VirtualIssuerPolicy,
) -> Result<VerifiedAssertion, VerifierError> {
    verify_virtual_issuer_event_at(encoded_b64, policy, Utc::now())
}

/// Verify a base64-encoded NIP-FI virtual-issuer event against `policy` at an
/// explicit wall-clock instant `now`.
///
/// Every failure returns a [`VerifierError`] whose [`VerifierError::denial_class`]
/// is [`super::denial::DenialClass::EvidenceRejected`] (`403`).
pub fn verify_virtual_issuer_event_at(
    encoded_b64: &str,
    policy: &VirtualIssuerPolicy,
    now: DateTime<Utc>,
) -> Result<VerifiedAssertion, VerifierError> {
    // 1. Bounded base64 decode before any JSON parsing.
    if encoded_b64.is_empty()
        || encoded_b64.len() > MAX_VIRTUAL_EVENT_B64_BYTES
        || encoded_b64.bytes().any(|b| b.is_ascii_whitespace())
    {
        return Err(VerifierError::MalformedToken);
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded_b64)
        .map_err(|_| VerifierError::MalformedToken)?;
    if decoded.is_empty() || decoded.len() > MAX_VIRTUAL_EVENT_BYTES {
        return Err(VerifierError::MalformedToken);
    }
    if std::str::from_utf8(&decoded).is_err() {
        return Err(VerifierError::MalformedToken);
    }

    // 2. Duplicate-rejecting JSON object parse + closed NIP-01 field set +
    //    strict lowercase hex check on id, pubkey, sig.
    let raw_obj = parse_unique_object(&decoded)?;
    validate_raw_event_object(&raw_obj)?;

    // 3. Parse the closed raw tag set BEFORE `nostr::Event` deserialization so
    //    `nostr::Tag` standard-tag normalization cannot mask leading zeros or
    //    extra elements on tags like `expiration` or `aud`.
    let parsed_tags = parse_raw_tags(&raw_obj)?;

    let event: Event =
        serde_json::from_slice(&decoded).map_err(|_| VerifierError::MalformedToken)?;

    // 4. Dedicated ephemeral event kind and empty content.
    if event.kind != Kind::Custom(VIRTUAL_ISSUER_EVENT_KIND) {
        return Err(VerifierError::TokenTypeRejected);
    }
    if !event.content.is_empty() {
        return Err(VerifierError::ClaimContractRejected);
    }

    // 5. Audience and expiration checks.
    if parsed_tags.aud.is_empty() {
        return Err(VerifierError::ClaimRejected);
    }
    if parsed_tags.aud != policy.expected_aud() {
        return Err(VerifierError::InvalidSignatureOrClaims);
    }

    let exp_secs = parse_canonical_positive_i64(parsed_tags.expiration)?;
    let exp = Utc
        .timestamp_opt(exp_secs, 0)
        .single()
        .ok_or(VerifierError::InvalidTimeBounds)?;

    // 6. Event time bounds (spec-exact: equality at expiry is expired).
    let iat_u64 = event.created_at.as_secs();
    let iat_secs = i64::try_from(iat_u64).map_err(|_| VerifierError::InvalidTimeBounds)?;
    if iat_secs <= 0 {
        return Err(VerifierError::InvalidTimeBounds);
    }
    let iat = Utc
        .timestamp_opt(iat_secs, 0)
        .single()
        .ok_or(VerifierError::InvalidTimeBounds)?;

    if exp <= iat {
        return Err(VerifierError::InvalidTimeBounds);
    }

    let skew = chrono::Duration::seconds(policy.skew_seconds() as i64);
    let max_age = chrono::Duration::seconds(policy.maximum_assertion_age_seconds() as i64);

    if now >= exp {
        return Err(VerifierError::Expired);
    }
    let max_iat = now
        .checked_add_signed(skew)
        .ok_or(VerifierError::InvalidTimeBounds)?;
    if iat > max_iat {
        return Err(VerifierError::NotYetValid);
    }
    let max_age_deadline = iat
        .checked_add_signed(max_age)
        .ok_or(VerifierError::InvalidTimeBounds)?;
    if now >= max_age_deadline {
        return Err(VerifierError::Expired);
    }

    let mut deadlines = vec![exp, max_age_deadline];

    // 7. Mode dispatch: self Client (0 `auth` tags) vs delegated Agent (1 `auth` tag).
    //    Presence of an `auth` tag commits to the Agent path; an invalid `auth`
    //    tag never falls back to self Client even when the signer is listed.
    let (actor_class, owner, subject, verification_key_id) = match parsed_tags.auth {
        None => {
            if !policy.trusts(&event.pubkey) {
                return Err(VerifierError::UnknownIssuer);
            }
            event
                .verify()
                .map_err(|_| VerifierError::InvalidSignatureOrClaims)?;
            let pk_hex = event.pubkey.to_hex();
            (
                ActorClass::Client,
                None,
                format!("client:{pk_hex}"),
                format!("self:{pk_hex}"),
            )
        }
        Some((owner_hex, conditions, sig_hex)) => {
            let owner = parse_lowercase_hex_pubkey(owner_hex)?;
            if owner == event.pubkey {
                return Err(VerifierError::ClaimRejected);
            }
            let sig = parse_lowercase_hex_sig(sig_hex)?;

            let delegation_deadline = validate_delegation_conditions(conditions, iat_u64, now)?;
            deadlines.push(delegation_deadline);

            if !policy.trusts(&owner) {
                return Err(VerifierError::UnknownIssuer);
            }

            verify_nip_oa_signature(&owner, &event.pubkey, conditions, &sig)?;
            event
                .verify()
                .map_err(|_| VerifierError::InvalidSignatureOrClaims)?;

            let owner_canon = owner.to_hex();
            let agent_canon = event.pubkey.to_hex();
            (
                ActorClass::Agent,
                Some(owner),
                format!("agent:{owner_canon}:{agent_canon}"),
                format!("delegated:{owner_canon}:{agent_canon}"),
            )
        }
    };

    let hard_deadline = deadlines
        .iter()
        .copied()
        .min()
        .ok_or(VerifierError::InvalidTimeBounds)?;

    Ok(VerifiedAssertion::seal_virtual(
        policy.issuer_id(),
        subject,
        event.pubkey,
        owner,
        actor_class,
        deadlines,
        iat,
        policy.assertion_policy_id(),
        TransportContractId::virtual_nostr_attached(),
        RevalidationDependencies::new(
            verification_key_id,
            1,
            hard_deadline,
            encoded_b64.to_owned(),
        ),
    ))
}

struct ParsedRawTags<'a> {
    aud: &'a str,
    expiration: &'a str,
    auth: Option<(&'a str, &'a str, &'a str)>,
}

/// Validate the raw JSON `tags` array before `nostr::Event` deserialization.
///
/// Closed tag set:
/// - `["aud", "<expected_aud>"]`: required, exactly 1, exact arity 2.
/// - `["expiration", "<unix-secs>"]`: required, exactly 1, exact arity 2.
/// - `["auth", "<owner-hex>", "<conditions>", "<sig-hex>"]`: optional (0 or 1),
///   exact arity 4.
///
/// Any non-string tag element, empty tag, wrong arity, duplicate, or unknown
/// tag name rejects.
fn parse_raw_tags(raw_obj: &Map<String, Value>) -> Result<ParsedRawTags<'_>, VerifierError> {
    let tags = raw_obj
        .get("tags")
        .and_then(Value::as_array)
        .ok_or(VerifierError::MalformedToken)?;

    let mut aud: Option<&str> = None;
    let mut expiration: Option<&str> = None;
    let mut auth: Option<(&str, &str, &str)> = None;

    for raw_tag in tags {
        let elems = raw_tag.as_array().ok_or(VerifierError::MalformedToken)?;
        let mut strs = Vec::with_capacity(elems.len());
        for elem in elems {
            let s = elem.as_str().ok_or(VerifierError::MalformedToken)?;
            strs.push(s);
        }
        let Some(&name) = strs.first() else {
            return Err(VerifierError::ClaimContractRejected);
        };
        match name {
            "aud" => {
                if strs.len() != 2 || aud.is_some() {
                    return Err(VerifierError::ClaimContractRejected);
                }
                aud = Some(strs[1]);
            }
            "expiration" => {
                if strs.len() != 2 || expiration.is_some() {
                    return Err(VerifierError::InvalidTimeBounds);
                }
                expiration = Some(strs[1]);
            }
            "auth" => {
                if strs.len() != 4 || auth.is_some() {
                    return Err(VerifierError::ClaimContractRejected);
                }
                auth = Some((strs[1], strs[2], strs[3]));
            }
            _ => return Err(VerifierError::ClaimContractRejected),
        }
    }

    let aud = aud.ok_or(VerifierError::ClaimContractRejected)?;
    let expiration = expiration.ok_or(VerifierError::InvalidTimeBounds)?;
    Ok(ParsedRawTags {
        aud,
        expiration,
        auth,
    })
}

/// Validate the raw JSON object before `nostr::Event` deserialization:
/// - closed NIP-01 top-level field set (`id`, `pubkey`, `created_at`, `kind`,
///   `tags`, `content`, `sig`);
/// - canonical lowercase hex for `id` (64), `pubkey` (64), and `sig` (128).
fn validate_raw_event_object(obj: &Map<String, Value>) -> Result<(), VerifierError> {
    const ALLOWED_FIELDS: [&str; 7] = [
        "id",
        "pubkey",
        "created_at",
        "kind",
        "tags",
        "content",
        "sig",
    ];
    if obj.len() != ALLOWED_FIELDS.len() {
        return Err(VerifierError::MalformedToken);
    }
    for key in obj.keys() {
        if !ALLOWED_FIELDS.contains(&key.as_str()) {
            return Err(VerifierError::MalformedToken);
        }
    }

    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or(VerifierError::MalformedToken)?;
    let pubkey = obj
        .get("pubkey")
        .and_then(Value::as_str)
        .ok_or(VerifierError::MalformedToken)?;
    let sig = obj
        .get("sig")
        .and_then(Value::as_str)
        .ok_or(VerifierError::MalformedToken)?;

    if !is_lowercase_hex_len(id, 64)
        || !is_lowercase_hex_len(pubkey, 64)
        || !is_lowercase_hex_len(sig, 128)
    {
        return Err(VerifierError::MalformedToken);
    }
    Ok(())
}

fn is_lowercase_hex_len(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn parse_lowercase_hex_pubkey(raw: &str) -> Result<PublicKey, VerifierError> {
    if !is_lowercase_hex_len(raw, 64) {
        return Err(VerifierError::ClaimRejected);
    }
    PublicKey::from_hex(raw).map_err(|_| VerifierError::ClaimRejected)
}

fn parse_lowercase_hex_sig(raw: &str) -> Result<Signature, VerifierError> {
    if !is_lowercase_hex_len(raw, 128) {
        return Err(VerifierError::ClaimRejected);
    }
    Signature::from_str(raw).map_err(|_| VerifierError::ClaimRejected)
}

fn parse_canonical_u64(raw: &str, min: u64, max: u64) -> Option<u64> {
    if raw.is_empty() {
        return None;
    }
    if raw.len() > 1 && raw.starts_with('0') {
        return None;
    }
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val = raw.parse::<u64>().ok()?;
    if val < min || val > max {
        return None;
    }
    Some(val)
}

fn parse_canonical_positive_i64(raw: &str) -> Result<i64, VerifierError> {
    let val =
        parse_canonical_u64(raw, 1, i64::MAX as u64).ok_or(VerifierError::InvalidTimeBounds)?;
    i64::try_from(val).map_err(|_| VerifierError::InvalidTimeBounds)
}

/// Validate a NIP-OA `<conditions>` string for NIP-FI virtual-issuer delegation.
///
/// Enforces:
/// 1. Non-empty canonical NIP-OA grammar (`kind=`, `created_at<`, `created_at>`,
///    `&`-delimited, no whitespace, no empty clauses, no leading zeros).
/// 2. At least one `kind=` clause, and every `kind=` clause equals
///    [`VIRTUAL_ISSUER_EVENT_KIND`] (`27236`), blocking unconditional or
///    other-kind NIP-OA tags from silently granting sign-in authority.
/// 3. At least one `created_at<T` upper bound.
/// 4. Every `created_at<T` and `created_at>T` clause holds for `event_created_at`.
/// 5. Wall-clock `now < T` holds for the tightest `created_at<T` upper bound,
///    which is returned so the verifier folds it into `authority_deadlines`.
fn validate_delegation_conditions(
    conditions: &str,
    event_created_at: u64,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>, VerifierError> {
    if conditions.is_empty()
        || conditions.len() > MAX_DELEGATION_CONDITIONS_BYTES
        || conditions.bytes().any(|b| b.is_ascii_whitespace())
    {
        return Err(VerifierError::ClaimContractRejected);
    }

    let mut has_kind_clause = false;
    let mut min_upper_bound: Option<u64> = None;

    for clause in conditions.split('&') {
        if clause.is_empty() {
            return Err(VerifierError::ClaimContractRejected);
        }
        if let Some(raw_kind) = clause.strip_prefix("kind=") {
            let kind = parse_canonical_u64(raw_kind, 0, NIP_OA_MAX_KIND)
                .ok_or(VerifierError::ClaimContractRejected)?;
            if kind != u64::from(VIRTUAL_ISSUER_EVENT_KIND) {
                return Err(VerifierError::ClaimContractRejected);
            }
            has_kind_clause = true;
        } else if let Some(raw_upper) = clause.strip_prefix("created_at<") {
            let upper = parse_canonical_u64(raw_upper, 0, NIP_OA_MAX_TIMESTAMP)
                .ok_or(VerifierError::ClaimContractRejected)?;
            if event_created_at >= upper {
                return Err(VerifierError::ClaimContractRejected);
            }
            min_upper_bound = Some(min_upper_bound.map_or(upper, |cur| cur.min(upper)));
        } else if let Some(raw_lower) = clause.strip_prefix("created_at>") {
            let lower = parse_canonical_u64(raw_lower, 0, NIP_OA_MAX_TIMESTAMP)
                .ok_or(VerifierError::ClaimContractRejected)?;
            if event_created_at <= lower {
                return Err(VerifierError::ClaimContractRejected);
            }
        } else {
            return Err(VerifierError::ClaimContractRejected);
        }
    }

    if !has_kind_clause {
        return Err(VerifierError::ClaimContractRejected);
    }
    let upper_secs = min_upper_bound.ok_or(VerifierError::ClaimContractRejected)?;
    let upper_i64 = i64::try_from(upper_secs).map_err(|_| VerifierError::InvalidTimeBounds)?;
    let upper_dt = Utc
        .timestamp_opt(upper_i64, 0)
        .single()
        .ok_or(VerifierError::InvalidTimeBounds)?;
    if now >= upper_dt {
        return Err(VerifierError::Expired);
    }
    Ok(upper_dt)
}

fn nip_oa_preimage_message(agent_pubkey: &PublicKey, conditions: &str) -> Message {
    let preimage = format!("nostr:agent-auth:{}:{conditions}", agent_pubkey.to_hex());
    let digest = Sha256Hash::hash(preimage.as_bytes());
    Message::from_digest(digest.to_byte_array())
}

fn verify_nip_oa_signature(
    owner: &PublicKey,
    agent: &PublicKey,
    conditions: &str,
    sig: &Signature,
) -> Result<(), VerifierError> {
    let message = nip_oa_preimage_message(agent, conditions);
    let xonly = owner
        .xonly()
        .map_err(|_| VerifierError::InvalidSignatureOrClaims)?;
    SECP256K1
        .verify_schnorr(sig, &message, &xonly)
        .map_err(|_| VerifierError::InvalidSignatureOrClaims)
}

// ── Public Event & Header Builders ────────────────────────────────────────────

/// Why a virtual-issuer assertion event or header could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VirtualAssertionBuildError {
    /// Expected audience was empty, oversized, or contained whitespace.
    #[error("invalid expected audience")]
    InvalidAudience,
    /// Event timestamps were invalid (`created_at == 0` or `expiration <= created_at`).
    #[error("invalid event time bounds")]
    InvalidTimeBounds,
    /// Owner pubkey matched agent pubkey (self-attestation is forbidden).
    #[error("owner and agent pubkeys must differ")]
    SelfAttestation,
    /// Delegation conditions failed the scoped NIP-OA contract.
    #[error("invalid scoped delegation conditions")]
    InvalidConditions,
    /// Supplied pre-signed `auth` tag was structurally malformed.
    #[error("invalid auth tag")]
    InvalidAuthTag,
    /// Event signing failed.
    #[error("failed to sign virtual assertion event: {0}")]
    Signing(String),
    /// Event serialization failed or exceeded [`MAX_VIRTUAL_EVENT_BYTES`].
    #[error("failed to encode virtual assertion event: {0}")]
    Encoding(String),
}

/// Format the canonical minimal scoped NIP-OA conditions string for delegating
/// virtual-issuer sign-in until `delegation_expires_at` (Unix seconds, exclusive).
pub fn default_delegation_conditions(delegation_expires_at: u64) -> String {
    format!("kind={VIRTUAL_ISSUER_EVENT_KIND}&created_at<{delegation_expires_at}")
}

/// Build and sign a self-authenticating (`ActorClass::Client`) virtual-issuer
/// assertion event (`kind:27236`).
pub fn build_self_virtual_assertion_event(
    client_keys: &Keys,
    expected_aud: &str,
    created_at: u64,
    expiration: u64,
) -> Result<Event, VirtualAssertionBuildError> {
    validate_builder_audience_and_times(expected_aud, created_at, expiration)?;
    let tags = vec![
        Tag::parse(["aud", expected_aud])
            .map_err(|e| VirtualAssertionBuildError::Encoding(e.to_string()))?,
        Tag::parse(["expiration", &expiration.to_string()])
            .map_err(|e| VirtualAssertionBuildError::Encoding(e.to_string()))?,
    ];
    EventBuilder::new(Kind::Custom(VIRTUAL_ISSUER_EVENT_KIND), "")
        .custom_created_at(Timestamp::from_secs(created_at))
        .tags(tags)
        .sign_with_keys(client_keys)
        .map_err(|e| VirtualAssertionBuildError::Signing(e.to_string()))
}

/// Build and sign a delegated (`ActorClass::Agent`) virtual-issuer assertion
/// event (`kind:27236`) using both `agent_keys` and `owner_keys`.
///
/// `delegation_conditions` must satisfy the scoped NIP-OA contract (e.g., from
/// [`default_delegation_conditions`]): non-empty, `kind=27236`, at least one
/// `created_at<T` satisfied by `created_at`.
pub fn build_delegated_virtual_assertion_event(
    agent_keys: &Keys,
    owner_keys: &Keys,
    expected_aud: &str,
    created_at: u64,
    expiration: u64,
    delegation_conditions: &str,
) -> Result<Event, VirtualAssertionBuildError> {
    validate_builder_audience_and_times(expected_aud, created_at, expiration)?;
    let agent_pk = agent_keys.public_key();
    let owner_pk = owner_keys.public_key();
    if owner_pk == agent_pk {
        return Err(VirtualAssertionBuildError::SelfAttestation);
    }
    let created_dt = i64::try_from(created_at)
        .ok()
        .and_then(|s| Utc.timestamp_opt(s, 0).single())
        .ok_or(VirtualAssertionBuildError::InvalidTimeBounds)?;
    validate_delegation_conditions(delegation_conditions, created_at, created_dt)
        .map_err(|_| VirtualAssertionBuildError::InvalidConditions)?;

    let message = nip_oa_preimage_message(&agent_pk, delegation_conditions);
    let sig = owner_keys.sign_schnorr(&message);
    let auth_tag = Tag::parse([
        "auth",
        &owner_pk.to_hex(),
        delegation_conditions,
        &sig.to_string(),
    ])
    .map_err(|e| VirtualAssertionBuildError::Encoding(e.to_string()))?;

    build_delegated_virtual_assertion_event_with_auth_tag(
        agent_keys,
        expected_aud,
        created_at,
        expiration,
        auth_tag,
    )
}

/// Build and sign a delegated (`ActorClass::Agent`) virtual-issuer assertion
/// event (`kind:27236`) attaching a pre-signed NIP-OA `auth` tag (for example
/// produced by an external KMS/HSM holding the owner key).
pub fn build_delegated_virtual_assertion_event_with_auth_tag(
    agent_keys: &Keys,
    expected_aud: &str,
    created_at: u64,
    expiration: u64,
    auth_tag: Tag,
) -> Result<Event, VirtualAssertionBuildError> {
    validate_builder_audience_and_times(expected_aud, created_at, expiration)?;
    let slice = auth_tag.as_slice();
    if slice.len() != 4 || slice[0] != "auth" {
        return Err(VirtualAssertionBuildError::InvalidAuthTag);
    }
    let tags = vec![
        Tag::parse(["aud", expected_aud])
            .map_err(|e| VirtualAssertionBuildError::Encoding(e.to_string()))?,
        Tag::parse(["expiration", &expiration.to_string()])
            .map_err(|e| VirtualAssertionBuildError::Encoding(e.to_string()))?,
        auth_tag,
    ];
    EventBuilder::new(Kind::Custom(VIRTUAL_ISSUER_EVENT_KIND), "")
        .custom_created_at(Timestamp::from_secs(created_at))
        .tags(tags)
        .sign_with_keys(agent_keys)
        .map_err(|e| VirtualAssertionBuildError::Signing(e.to_string()))
}

/// Encode a signed virtual-issuer event into the standard RFC 4648 base64
/// payload (the part after `"Nostr "` in `Nostr-Federated-Identity`).
pub fn encode_virtual_assertion_payload(
    event: &Event,
) -> Result<String, VirtualAssertionBuildError> {
    let json = serde_json::to_vec(event)
        .map_err(|e| VirtualAssertionBuildError::Encoding(e.to_string()))?;
    if json.len() > MAX_VIRTUAL_EVENT_BYTES {
        return Err(VirtualAssertionBuildError::Encoding(format!(
            "encoded event exceeds {MAX_VIRTUAL_EVENT_BYTES} bytes"
        )));
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(json))
}

/// Encode a signed virtual-issuer event into the complete
/// `Nostr-Federated-Identity` header value (`"Nostr <standard-base64>"`).
pub fn encode_virtual_assertion_header(
    event: &Event,
) -> Result<String, VirtualAssertionBuildError> {
    let payload = encode_virtual_assertion_payload(event)?;
    Ok(format!("{VIRTUAL_ISSUER_SCHEME} {payload}"))
}

fn validate_builder_audience_and_times(
    expected_aud: &str,
    created_at: u64,
    expiration: u64,
) -> Result<(), VirtualAssertionBuildError> {
    if expected_aud.is_empty()
        || expected_aud.len() > MAX_URI_LEN
        || expected_aud.bytes().any(|b| b.is_ascii_whitespace())
    {
        return Err(VirtualAssertionBuildError::InvalidAudience);
    }
    if created_at == 0 || expiration <= created_at || i64::try_from(expiration).is_err() {
        return Err(VirtualAssertionBuildError::InvalidTimeBounds);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nip_fi::command::{CommandIssuerPolicy, CommandPolicyError};
    use crate::nip_fi::config::{FreshnessClass, IssuerPolicy, IssuerPolicyError, TokenClass};
    use crate::nip_fi::denial::DenialClass;
    use crate::nip_fi::jwks::JwksSourceContract;
    use jsonwebtoken::Algorithm;

    const AUD_A: &str = "https://community-a.example.org";
    const AUD_B: &str = "https://community-b.example.org";
    const NOW_SECS: u64 = 1_800_000_000;

    fn now() -> DateTime<Utc> {
        Utc.timestamp_opt(NOW_SECS as i64, 0).single().unwrap()
    }

    /// Sign a raw NIP-01 JSON event directly without `nostr::Tag` standard-tag
    /// normalization, so wire-level edge cases (leading-zero expiration, extra
    /// elements on standard tags, non-canonical tags) are genuinely signed and
    /// tested end-to-end.
    fn sign_raw_json_event(
        keys: &Keys,
        kind: u16,
        created_at: u64,
        content: &str,
        raw_tags: Value,
    ) -> String {
        let pk_hex = keys.public_key().to_hex();
        let serialized = serde_json::json!([0, pk_hex, created_at, kind, raw_tags, content]);
        let preimage = serde_json::to_string(&serialized).expect("serialize NIP-01 preimage");
        let digest = Sha256Hash::hash(preimage.as_bytes());
        let id_hex = hex::encode(digest.to_byte_array());
        let msg = Message::from_digest(digest.to_byte_array());
        let sig = keys.sign_schnorr(&msg);
        serde_json::json!({
            "id": id_hex,
            "pubkey": pk_hex,
            "created_at": created_at,
            "kind": kind,
            "tags": raw_tags,
            "content": content,
            "sig": sig.to_string(),
        })
        .to_string()
    }

    fn raw_b64(json: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(json.as_bytes())
    }

    fn sign_nip_oa_tag_json(owner: &Keys, agent: &PublicKey, conditions: &str) -> Value {
        let msg = nip_oa_preimage_message(agent, conditions);
        let sig = owner.sign_schnorr(&msg);
        serde_json::json!([
            "auth",
            owner.public_key().to_hex(),
            conditions,
            sig.to_string(),
        ])
    }

    #[test]
    fn self_client_valid_event_seals_client_assertion() {
        let client = Keys::generate();
        let policy =
            VirtualIssuerPolicy::new(AUD_A.to_owned(), [client.public_key()]).expect("valid");
        let event = build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS, NOW_SECS + 120)
            .expect("build self event");
        let payload = encode_virtual_assertion_payload(&event).expect("encode payload");
        let header = encode_virtual_assertion_header(&event).expect("encode header");
        assert_eq!(header, format!("Nostr {payload}"));

        let verified =
            verify_virtual_issuer_event_at(&payload, &policy, now()).expect("verify self event");

        assert!(verified.is_virtual_issuer());
        assert_eq!(verified.identity().issuer(), virtual_issuer_id(AUD_A));
        assert_eq!(
            virtual_issuer_audience(verified.identity().issuer()),
            Some(AUD_A)
        );
        assert_eq!(
            verified.identity().subject(),
            format!("client:{}", client.public_key().to_hex())
        );
        assert_eq!(verified.actor_class(), ActorClass::Client);
        assert_eq!(verified.asserted_key(), Some(client.public_key()));
        assert_eq!(verified.owner(), None);
        assert!(verified.profile_assertion().is_none());
        assert!(verified.capabilities().is_empty());
        assert_eq!(verified.issued_at(), now());
        assert_eq!(
            verified.upstream_authority_deadline(),
            Utc.timestamp_opt((NOW_SECS + 120) as i64, 0)
                .single()
                .unwrap()
        );
        assert_eq!(verified.assertion_policy_id(), policy.assertion_policy_id());
        assert_eq!(
            verified.transport_contract_id(),
            TransportContractId::virtual_nostr_attached()
        );
        assert_ne!(
            verified.transport_contract_id(),
            TransportContractId::core_client_attached()
        );
        assert_eq!(
            verified.revalidation_dependencies().verification_key_id(),
            format!("self:{}", client.public_key().to_hex())
        );
        assert_eq!(
            verified
                .revalidation_dependencies()
                .confidential_assertion()
                .compact_jws(),
            payload
        );
    }

    #[test]
    fn delegated_agent_valid_event_seals_agent_assertion_with_delegation_deadline() {
        let owner = Keys::generate();
        let agent = Keys::generate();
        // Only `owner` is allowlisted; `agent` is NOT listed.
        let policy =
            VirtualIssuerPolicy::new(AUD_A.to_owned(), [owner.public_key()]).expect("valid");
        let delegation_exp = NOW_SECS + 90;
        let conditions = default_delegation_conditions(delegation_exp);
        let event = build_delegated_virtual_assertion_event(
            &agent,
            &owner,
            AUD_A,
            NOW_SECS,
            NOW_SECS + 200,
            &conditions,
        )
        .expect("build delegated event");
        let payload = encode_virtual_assertion_payload(&event).expect("encode payload");

        let verified = verify_virtual_issuer_event_at(&payload, &policy, now())
            .expect("verify delegated event");

        assert!(verified.is_virtual_issuer());
        assert_eq!(verified.identity().issuer(), virtual_issuer_id(AUD_A));
        assert_eq!(
            verified.identity().subject(),
            format!(
                "agent:{}:{}",
                owner.public_key().to_hex(),
                agent.public_key().to_hex()
            )
        );
        assert_eq!(verified.actor_class(), ActorClass::Agent);
        assert_eq!(verified.asserted_key(), Some(agent.public_key()));
        assert_eq!(verified.owner(), Some(owner.public_key()));
        assert!(verified.profile_assertion().is_none());
        // Delegation upper bound (NOW + 90) is earlier than exp (NOW + 200) and max_age (NOW + 300).
        assert_eq!(
            verified.upstream_authority_deadline(),
            Utc.timestamp_opt(delegation_exp as i64, 0)
                .single()
                .unwrap()
        );
        assert_eq!(
            verified.revalidation_dependencies().verification_key_id(),
            format!(
                "delegated:{}:{}",
                owner.public_key().to_hex(),
                agent.public_key().to_hex()
            )
        );
    }

    #[test]
    fn single_allowlist_permits_both_self_and_delegation_for_same_listed_key() {
        let org = Keys::generate();
        let agent = Keys::generate();
        let unlisted = Keys::generate();

        let policy = VirtualIssuerPolicy::new(AUD_A.to_owned(), [org.public_key()]).unwrap();

        // Listed org signs in for itself -> Client.
        let self_event =
            build_self_virtual_assertion_event(&org, AUD_A, NOW_SECS, NOW_SECS + 120).unwrap();
        let self_verified = verify_virtual_issuer_event_at(
            &encode_virtual_assertion_payload(&self_event).unwrap(),
            &policy,
            now(),
        )
        .expect("listed key self-login succeeds");
        assert_eq!(self_verified.actor_class(), ActorClass::Client);
        assert_eq!(self_verified.owner(), None);

        // Same listed org vouches for unlisted agent -> Agent.
        let cond = default_delegation_conditions(NOW_SECS + 120);
        let agent_event = build_delegated_virtual_assertion_event(
            &agent,
            &org,
            AUD_A,
            NOW_SECS,
            NOW_SECS + 120,
            &cond,
        )
        .unwrap();
        let agent_verified = verify_virtual_issuer_event_at(
            &encode_virtual_assertion_payload(&agent_event).unwrap(),
            &policy,
            now(),
        )
        .expect("listed owner delegation succeeds");
        assert_eq!(agent_verified.actor_class(), ActorClass::Agent);
        assert_eq!(agent_verified.asserted_key(), Some(agent.public_key()));
        assert_eq!(agent_verified.owner(), Some(org.public_key()));

        // Unlisted key cannot self-login or vouch for an agent.
        let unlisted_self =
            build_self_virtual_assertion_event(&unlisted, AUD_A, NOW_SECS, NOW_SECS + 120).unwrap();
        let err = verify_virtual_issuer_event_at(
            &encode_virtual_assertion_payload(&unlisted_self).unwrap(),
            &policy,
            now(),
        )
        .unwrap_err();
        assert_eq!(err, VerifierError::UnknownIssuer);
        assert_eq!(err.denial_class(), DenialClass::EvidenceRejected);

        let unlisted_delegated = build_delegated_virtual_assertion_event(
            &agent,
            &unlisted,
            AUD_A,
            NOW_SECS,
            NOW_SECS + 120,
            &cond,
        )
        .unwrap();
        let err = verify_virtual_issuer_event_at(
            &encode_virtual_assertion_payload(&unlisted_delegated).unwrap(),
            &policy,
            now(),
        )
        .unwrap_err();
        assert_eq!(err, VerifierError::UnknownIssuer);
        assert_eq!(err.denial_class(), DenialClass::EvidenceRejected);
    }

    #[test]
    fn disabled_empty_policy_rejects_with_evidence_rejected() {
        let client = Keys::generate();
        let disabled = VirtualIssuerPolicy::new(AUD_A.to_owned(), []).unwrap();
        assert!(!disabled.is_enabled());
        let event =
            build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS, NOW_SECS + 120).unwrap();
        let payload = encode_virtual_assertion_payload(&event).unwrap();
        let err = verify_virtual_issuer_event_at(&payload, &disabled, now()).unwrap_err();
        assert_eq!(err, VerifierError::UnknownIssuer);
        assert_eq!(err.denial_class(), DenialClass::EvidenceRejected);
    }

    #[test]
    fn cross_community_audience_mismatch_rejected() {
        let client = Keys::generate();
        let policy_b = VirtualIssuerPolicy::new(AUD_B.to_owned(), [client.public_key()]).unwrap();
        let event_for_a =
            build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS, NOW_SECS + 120).unwrap();
        let payload = encode_virtual_assertion_payload(&event_for_a).unwrap();

        let err = verify_virtual_issuer_event_at(&payload, &policy_b, now()).unwrap_err();
        assert_eq!(err, VerifierError::InvalidSignatureOrClaims);
        assert_eq!(err.denial_class(), DenialClass::EvidenceRejected);
    }

    #[test]
    fn wrong_event_kinds_rejected() {
        let client = Keys::generate();
        let policy = VirtualIssuerPolicy::new(AUD_A.to_owned(), [client.public_key()]).unwrap();

        for wrong_kind in [0u16, 1, 22242, 24242, 27235] {
            let json = sign_raw_json_event(
                &client,
                wrong_kind,
                NOW_SECS,
                "",
                serde_json::json!([["aud", AUD_A], ["expiration", (NOW_SECS + 120).to_string()],]),
            );
            let err = verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err();
            assert_eq!(
                err,
                VerifierError::TokenTypeRejected,
                "kind {wrong_kind} must reject"
            );
            assert_eq!(err.denial_class(), DenialClass::EvidenceRejected);
        }
    }

    #[test]
    fn non_empty_content_and_unknown_or_malformed_raw_tags_rejected() {
        let client = Keys::generate();
        let policy = VirtualIssuerPolicy::new(AUD_A.to_owned(), [client.public_key()]).unwrap();
        let exp = (NOW_SECS + 120).to_string();

        // Non-empty content
        let json = sign_raw_json_event(
            &client,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "not empty",
            serde_json::json!([["aud", AUD_A], ["expiration", &exp]]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::ClaimContractRejected
        );

        // Unknown tag
        let json = sign_raw_json_event(
            &client,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([
                ["aud", AUD_A],
                ["expiration", &exp],
                ["p", client.public_key().to_hex()],
            ]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::ClaimContractRejected
        );

        // Duplicate aud tag
        let json = sign_raw_json_event(
            &client,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["aud", AUD_A], ["expiration", &exp]]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::ClaimContractRejected
        );

        // Extra element in aud tag
        let json = sign_raw_json_event(
            &client,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A, "extra"], ["expiration", &exp]]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::ClaimContractRejected
        );

        // Missing expiration tag
        let json = sign_raw_json_event(
            &client,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A]]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::InvalidTimeBounds
        );

        // Leading zero in raw wire expiration tag (caught before `nostr::Tag` normalization)
        let json = sign_raw_json_event(
            &client,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["expiration", format!("0{exp}")]]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::InvalidTimeBounds
        );

        // Extra element in raw wire expiration tag (caught before `nostr::Tag` normalization)
        let json = sign_raw_json_event(
            &client,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["expiration", &exp, "extra"]]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::InvalidTimeBounds
        );

        // Non-string element in tags array
        let json = sign_raw_json_event(
            &client,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["expiration", NOW_SECS + 120]]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::MalformedToken
        );
    }

    #[test]
    fn time_bounds_are_enforced_with_strict_expiry_equality() {
        let client = Keys::generate();
        let policy = VirtualIssuerPolicy::new(AUD_A.to_owned(), [client.public_key()])
            .unwrap()
            .with_time_bounds(60, 300)
            .unwrap();

        // Exact boundary: now == exp -> expired.
        let ev =
            build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS - 10, NOW_SECS).unwrap();
        assert_eq!(
            verify_virtual_issuer_event_at(
                &encode_virtual_assertion_payload(&ev).unwrap(),
                &policy,
                now()
            )
            .unwrap_err(),
            VerifierError::Expired
        );

        // Exact boundary: now == iat + max_age -> expired even if exp > now.
        let ev = build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS - 300, NOW_SECS + 600)
            .unwrap();
        assert_eq!(
            verify_virtual_issuer_event_at(
                &encode_virtual_assertion_payload(&ev).unwrap(),
                &policy,
                now()
            )
            .unwrap_err(),
            VerifierError::Expired
        );

        // Future created_at beyond skew -> NotYetValid.
        let ev = build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS + 61, NOW_SECS + 200)
            .unwrap();
        assert_eq!(
            verify_virtual_issuer_event_at(
                &encode_virtual_assertion_payload(&ev).unwrap(),
                &policy,
                now()
            )
            .unwrap_err(),
            VerifierError::NotYetValid
        );

        // Future created_at within skew (exact +60) -> accepted.
        let ev = build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS + 60, NOW_SECS + 200)
            .unwrap();
        assert!(verify_virtual_issuer_event_at(
            &encode_virtual_assertion_payload(&ev).unwrap(),
            &policy,
            now()
        )
        .is_ok());

        // exp <= iat -> InvalidTimeBounds.
        let json = sign_raw_json_event(
            &client,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["expiration", NOW_SECS.to_string()]]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::InvalidTimeBounds
        );
    }

    #[test]
    fn delegated_agent_rejects_unconditional_wrong_kind_and_expired_nip_oa_tags() {
        let owner = Keys::generate();
        let agent = Keys::generate();
        let policy = VirtualIssuerPolicy::new(AUD_A.to_owned(), [owner.public_key()]).unwrap();
        let exp = (NOW_SECS + 120).to_string();

        // 1. Unconditional NIP-OA tag ("") MUST be rejected so general ownership tags
        //    cannot silently become NIP-FI sign-in credentials.
        let unconditional = sign_nip_oa_tag_json(&owner, &agent.public_key(), "");
        let json = sign_raw_json_event(
            &agent,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["expiration", &exp], unconditional]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::ClaimContractRejected
        );

        // 2. Wrong-kind NIP-OA tag (kind=9 with upper bound) MUST be rejected.
        let wrong_kind = sign_nip_oa_tag_json(
            &owner,
            &agent.public_key(),
            &format!("kind=9&created_at<{}", NOW_SECS + 120),
        );
        let json = sign_raw_json_event(
            &agent,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["expiration", &exp], wrong_kind]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::ClaimContractRejected
        );

        // 3. Kind-scoped but missing `created_at<T` upper bound MUST be rejected.
        let no_upper = sign_nip_oa_tag_json(
            &owner,
            &agent.public_key(),
            &format!("kind={VIRTUAL_ISSUER_EVENT_KIND}"),
        );
        let json = sign_raw_json_event(
            &agent,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["expiration", &exp], no_upper]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::ClaimContractRejected
        );

        // 4. Wall-clock delegation expiry: agent backdates `created_at` slightly
        //    (still within max_age and < T), while wall-clock `now >= T`.
        //    MUST reject as Expired!
        let backdated_iat = NOW_SECS - 30;
        let wall_expired_t = NOW_SECS; // event.created_at < T holds, but now >= T!
        let cond = default_delegation_conditions(wall_expired_t);
        let ev = build_delegated_virtual_assertion_event(
            &agent,
            &owner,
            AUD_A,
            backdated_iat,
            NOW_SECS + 120,
            &cond,
        )
        .unwrap();
        assert_eq!(
            verify_virtual_issuer_event_at(
                &encode_virtual_assertion_payload(&ev).unwrap(),
                &policy,
                now()
            )
            .unwrap_err(),
            VerifierError::Expired
        );

        // 5. Lower bound `created_at>` respected: fails when created_at <= lower, passes when >.
        let cond_fail = format!(
            "kind={VIRTUAL_ISSUER_EVENT_KIND}&created_at>{}&created_at<{}",
            NOW_SECS,
            NOW_SECS + 120
        );
        let tag_fail = sign_nip_oa_tag_json(&owner, &agent.public_key(), &cond_fail);
        let json = sign_raw_json_event(
            &agent,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["expiration", &exp], tag_fail]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::ClaimContractRejected
        );

        let cond_ok = format!(
            "kind={VIRTUAL_ISSUER_EVENT_KIND}&created_at>{}&created_at<{}",
            NOW_SECS - 1,
            NOW_SECS + 120
        );
        let ev = build_delegated_virtual_assertion_event(
            &agent,
            &owner,
            AUD_A,
            NOW_SECS,
            NOW_SECS + 120,
            &cond_ok,
        )
        .unwrap();
        assert!(verify_virtual_issuer_event_at(
            &encode_virtual_assertion_payload(&ev).unwrap(),
            &policy,
            now()
        )
        .is_ok());
    }

    #[test]
    fn delegated_agent_rejects_self_attestation_duplicate_auth_and_forged_signatures_without_self_fallback(
    ) {
        let owner = Keys::generate();
        let agent = Keys::generate();
        let other_agent = Keys::generate();
        // Both `agent` and `owner` are listed to prove an invalid `auth` tag
        // NEVER falls back to self `Client` admission.
        let policy =
            VirtualIssuerPolicy::new(AUD_A.to_owned(), [agent.public_key(), owner.public_key()])
                .unwrap();

        let cond = default_delegation_conditions(NOW_SECS + 120);
        let exp = (NOW_SECS + 120).to_string();

        // Self-attestation (owner == agent) rejected even though owner is allowlisted.
        let self_auth = sign_nip_oa_tag_json(&owner, &owner.public_key(), &cond);
        let json = sign_raw_json_event(
            &owner,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["expiration", &exp], self_auth]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::ClaimRejected
        );

        // Tag signed for `other_agent` attached to `agent`'s event MUST reject
        // and MUST NOT fall back to self Client even though `agent` is listed.
        let stolen_tag = sign_nip_oa_tag_json(&owner, &other_agent.public_key(), &cond);
        let json = sign_raw_json_event(
            &agent,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["expiration", &exp], stolen_tag]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::InvalidSignatureOrClaims
        );

        // Duplicate `auth` tags MUST reject.
        let tag1 = sign_nip_oa_tag_json(&owner, &agent.public_key(), &cond);
        let tag2 = sign_nip_oa_tag_json(&owner, &agent.public_key(), &cond);
        let json = sign_raw_json_event(
            &agent,
            VIRTUAL_ISSUER_EVENT_KIND,
            NOW_SECS,
            "",
            serde_json::json!([["aud", AUD_A], ["expiration", &exp], tag1, tag2]),
        );
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&json), &policy, now()).unwrap_err(),
            VerifierError::ClaimContractRejected
        );
    }

    #[test]
    fn malformed_base64_oversized_duplicate_json_and_tampered_sig_rejected() {
        let client = Keys::generate();
        let policy = VirtualIssuerPolicy::new(AUD_A.to_owned(), [client.public_key()]).unwrap();

        for bad in ["", "   ", "not!base64", "abc def"] {
            assert_eq!(
                verify_virtual_issuer_event_at(bad, &policy, now()).unwrap_err(),
                VerifierError::MalformedToken
            );
        }

        let huge = "A".repeat(MAX_VIRTUAL_EVENT_B64_BYTES + 4);
        assert_eq!(
            verify_virtual_issuer_event_at(&huge, &policy, now()).unwrap_err(),
            VerifierError::MalformedToken
        );

        let valid =
            build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS, NOW_SECS + 120).unwrap();
        let json = serde_json::to_string(&valid).unwrap();

        // Duplicate top-level JSON key rejected
        let dup_json = format!("{{\"kind\":{VIRTUAL_ISSUER_EVENT_KIND},{}", &json[1..]);
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&dup_json), &policy, now()).unwrap_err(),
            VerifierError::DuplicateMember
        );

        // Extra unknown top-level JSON key rejected
        let extra_json = format!("{{\"extra\":1,{}", &json[1..]);
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&extra_json), &policy, now()).unwrap_err(),
            VerifierError::MalformedToken
        );

        // Tampered event signature rejected
        let mut obj: Map<String, Value> = serde_json::from_str(&json).unwrap();
        let mut sig = obj["sig"].as_str().unwrap().to_owned();
        let flipped = if sig.starts_with('0') { "1" } else { "0" };
        sig.replace_range(0..1, flipped);
        obj.insert("sig".to_owned(), Value::String(sig));
        let tampered = serde_json::to_string(&obj).unwrap();
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&tampered), &policy, now()).unwrap_err(),
            VerifierError::InvalidSignatureOrClaims
        );

        // Uppercase pubkey rejected before signature verification
        let mut upper_obj: Map<String, Value> = serde_json::from_str(&json).unwrap();
        let upper_pk = upper_obj["pubkey"].as_str().unwrap().to_uppercase();
        upper_obj.insert("pubkey".to_owned(), Value::String(upper_pk));
        let upper_json = serde_json::to_string(&upper_obj).unwrap();
        assert_eq!(
            verify_virtual_issuer_event_at(&raw_b64(&upper_json), &policy, now()).unwrap_err(),
            VerifierError::MalformedToken
        );
    }

    #[test]
    fn assertion_policy_id_is_semantic_and_excludes_key_lists() {
        let k1 = Keys::generate().public_key();
        let k2 = Keys::generate().public_key();

        let p1 = VirtualIssuerPolicy::new(AUD_A.to_owned(), [k1]).unwrap();
        let p2 = VirtualIssuerPolicy::new(AUD_A.to_owned(), [k1, k2]).unwrap();
        assert_eq!(
            p1.assertion_policy_id(),
            p2.assertion_policy_id(),
            "mutable key list updates must not churn assertion_policy_id"
        );

        let p_other_aud = VirtualIssuerPolicy::new(AUD_B.to_owned(), [k1]).unwrap();
        assert_ne!(p1.assertion_policy_id(), p_other_aud.assertion_policy_id());

        let p_other_age = VirtualIssuerPolicy::new(AUD_A.to_owned(), [k1])
            .unwrap()
            .with_time_bounds(60, 600)
            .unwrap();
        assert_ne!(p1.assertion_policy_id(), p_other_age.assertion_policy_id());
    }

    #[test]
    fn reserved_virtual_issuer_namespace_is_rejected_by_jwt_and_command_policies() {
        let reserved = virtual_issuer_id(AUD_A);
        assert!(is_virtual_issuer(&reserved));
        assert_eq!(virtual_issuer_audience(&reserved), Some(AUD_A));
        assert_eq!(virtual_issuer_audience(VIRTUAL_ISSUER_PREFIX), None);
        assert_eq!(virtual_issuer_audience("https://issuer.example.org"), None);
        assert!(!is_virtual_issuer("https://issuer.example.org"));

        let contract = JwksSourceContract::new(
            "https://issuer.example.org/.well-known/jwks.json".to_owned(),
            300,
            3600,
        )
        .unwrap();
        let jwt_err = IssuerPolicy::new(
            reserved.clone(),
            vec!["https://relay.example.org".to_owned()],
            TokenClass::DedicatedNipFi,
            FreshnessClass::OfflineJwt,
            vec![Algorithm::ES256],
            60,
            3600,
            None,
            contract,
        )
        .unwrap_err();
        assert_eq!(jwt_err, IssuerPolicyError::InvalidIssuer);

        let cmd_err = CommandIssuerPolicy::new(reserved, 60, vec!["admin-service".to_owned()], 16)
            .unwrap_err();
        assert_eq!(cmd_err, CommandPolicyError::ReservedIssuer);
    }

    #[test]
    fn policy_and_builder_validation_rejects_invalid_inputs() {
        assert_eq!(
            VirtualIssuerPolicy::new(String::new(), []).unwrap_err(),
            VirtualIssuerPolicyError::EmptyAudience
        );
        assert_eq!(
            VirtualIssuerPolicy::new("https://bad host.example".to_owned(), []).unwrap_err(),
            VirtualIssuerPolicyError::InvalidAudience
        );
        assert_eq!(
            VirtualIssuerPolicy::new(AUD_A.to_owned(), [])
                .unwrap()
                .with_time_bounds(MAX_SKEW_SECONDS + 1, 300)
                .unwrap_err(),
            VirtualIssuerPolicyError::InvalidSkew
        );
        assert_eq!(
            VirtualIssuerPolicy::new(AUD_A.to_owned(), [])
                .unwrap()
                .with_time_bounds(60, 0)
                .unwrap_err(),
            VirtualIssuerPolicyError::InvalidMaxAge
        );
        assert_eq!(
            VirtualIssuerPolicy::new(AUD_A.to_owned(), [])
                .unwrap()
                .with_time_bounds(60, MAX_ASSERTION_AGE_SECONDS + 1)
                .unwrap_err(),
            VirtualIssuerPolicyError::InvalidMaxAge
        );

        let keys = Keys::generate();
        let cond = default_delegation_conditions(NOW_SECS + 120);
        assert_eq!(
            build_delegated_virtual_assertion_event(
                &keys,
                &keys,
                AUD_A,
                NOW_SECS,
                NOW_SECS + 120,
                &cond
            )
            .unwrap_err(),
            VirtualAssertionBuildError::SelfAttestation
        );
        assert_eq!(
            build_delegated_virtual_assertion_event(
                &Keys::generate(),
                &keys,
                AUD_A,
                NOW_SECS,
                NOW_SECS + 120,
                ""
            )
            .unwrap_err(),
            VirtualAssertionBuildError::InvalidConditions
        );
    }
}
