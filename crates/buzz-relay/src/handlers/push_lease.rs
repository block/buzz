//! Strict NIP-PL kind:30350 envelope and plaintext validation.
//!
//! This module performs only syntax/policy validation. Tenant selection remains
//! the caller's responsibility and must come from `TenantContext`, never from
//! the decrypted `origin` member.

use std::collections::HashSet;

use nostr::Event;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use sha2::Digest as _;

/// Message kinds that can produce a mobile Activity-inbox notification.
/// Generic Nostr notes and non-message workflow/agent events are deliberately
/// excluded from the pre-release testing MVP.
pub(crate) const PUSH_KINDS: &[u64] = &[9, 40_002, 45_001, 45_003];

/// NIP-PL addressable push-lease event kind.
pub const KIND_PUSH_LEASE: u32 = 30_350;

/// The NIP-11 `supported_extensions` name that offers lease plaintext v2,
/// which adds [`LeasePlaintext::skip_aware`]. Every relay of this build
/// accepts v2, but one built before it rejects a v2 lease, so the name is
/// listed only once an operator says every relay node behind the origin
/// accepts it (`BUZZ_PUSH_LEASE_V2_ADVERTISED`), and a client sends v2 only
/// where it is listed. It is a name rather than a push-descriptor member
/// because shipped phones reject a descriptor with a member they don't know.
pub const LEASE_V2_EXTENSION: &str = "buzz-push-lease-v2";
/// Largest integer represented exactly by interoperable JSON number implementations.
pub const MAX_SAFE_JSON_INTEGER: u64 = (1_u64 << 53) - 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseEnvelope {
    pub installation_id: String,
    pub expiration: i64,
    pub executor_key_id: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LeasePlaintext {
    pub v: u64,
    pub origin: String,
    pub generation: u64,
    pub active: bool,
    pub transport: Option<String>,
    pub endpoint: Option<String>,
    pub subscriptions: Option<Vec<Subscription>>,
    /// The installation can exclude skipped messages from opaque previews.
    /// Only an active v2 lease can opt in, and the default is false.
    #[serde(default)]
    pub skip_aware: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    pub filter: Map<String, Value>,
    pub class: String,
    #[serde(default)]
    pub ignore: Vec<Map<String, Value>>,
    pub suppress: Option<Suppress>,
    /// Opt-in to group mentions (`buzz-push-groups`): members of a
    /// mentionable group the event tags with `g` count as `p`-tagged. It is
    /// the lease's: set on every subscription or none, since a queued wake
    /// records its lease, not the subscription that matched. Accepted on the
    /// wire only; the relay stores it as the lease's `groups_generation`,
    /// never in the stored subscriptions. Without it, matching reads only
    /// literal `p` tags. Whether the key was sent is kept, null included
    /// (`Some(None)` is not `None`), so a relay with the switch off can
    /// refuse the key as an unknown field whatever its value, as a relay
    /// without groups does, and one with it on can refuse a null.
    #[serde(
        default,
        deserialize_with = "key_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub groups: Option<Option<bool>>,
}

/// Deserialize a key that is present, null or not, as `Some(..)`; an absent
/// key stays `None` through `#[serde(default)]`.
fn key_present<'de, D>(deserializer: D) -> Result<Option<Option<bool>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<bool>::deserialize(deserializer).map(Some)
}

impl Subscription {
    /// Whether the subscription opts into group mentions.
    pub(crate) fn opts_into_groups(&self) -> bool {
        self.groups == Some(Some(true))
    }
}

/// The largest `p_tags_max` a `groups` subscription may set. A group
/// subscription must set one, so matching never needs more than
/// [`buzz_db::channel_members::MENTIONABLE_GROUP_READ_CAP`] members of a
/// group: that many proves the limit is exceeded.
pub(crate) const GROUP_P_TAGS_MAX: u64 = 20;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Suppress {
    pub p_tags_max: u64,
}

pub struct LeaseLimits<'a> {
    pub expected_origin: &'a str,
    pub author_hex: &'a str,
    pub transport: &'a str,
    pub supported_classes: &'a [&'a str],
    pub push_kinds: &'a [u64],
    pub max_subscriptions: usize,
    pub max_kinds: usize,
    pub max_authors: usize,
    pub max_h: usize,
    pub max_tag_values: usize,
    pub max_ignore: usize,
    pub max_endpoint_len: usize,
    pub max_string_len: usize,
    /// Whether the relay accepts `groups` subscriptions: it advertises
    /// `buzz-push-groups` (push and group mentions on).
    pub groups: bool,
}

/// Validate the signed event's public tags and lease lifetime.
pub fn validate_envelope(
    event: &Event,
    now: i64,
    allowed_skew_secs: i64,
    max_lease_ttl_secs: i64,
    max_content_len: usize,
) -> Result<LeaseEnvelope, String> {
    if event.kind.as_u16() as u32 != KIND_PUSH_LEASE {
        return Err("wrong event kind".into());
    }
    if event.content.len() > max_content_len {
        return Err("content too long".into());
    }

    let mut d = None;
    let mut expiration = None;
    let mut exec = None;
    let mut alt_seen = false;
    for tag in event.tags.iter() {
        let parts = tag.as_slice();
        let Some(name) = parts.first().map(String::as_str) else {
            return Err("empty public tag".into());
        };
        if parts.len() != 2 {
            return Err(format!("{name} tag must have exactly one value"));
        }
        let value = &parts[1];
        match name {
            "d" if d.replace(value.clone()).is_none() => {}
            "expiration" if expiration.replace(value.clone()).is_none() => {}
            "exec" if exec.replace(value.clone()).is_none() => {}
            "alt" if !alt_seen => alt_seen = true,
            "d" | "expiration" | "exec" | "alt" => {
                return Err(format!("duplicate {name} tag"));
            }
            _ => return Err(format!("unexpected public tag: {name}")),
        }
    }

    let installation_id = d.ok_or_else(|| "missing d tag".to_string())?;
    if installation_id.is_empty() || installation_id.len() > 64 {
        return Err("invalid d tag length".into());
    }
    let expiration = expiration
        .ok_or_else(|| "missing expiration tag".to_string())?
        .parse::<i64>()
        .map_err(|_| "expiration must be integer Unix seconds".to_string())?;
    if expiration <= now - allowed_skew_secs {
        return Err("lease already expired".into());
    }
    if expiration > now + max_lease_ttl_secs {
        return Err("lease ttl too long".into());
    }
    let executor_key_id = exec.ok_or_else(|| "missing exec tag".to_string())?;
    if executor_key_id.is_empty() {
        return Err("empty exec tag".into());
    }

    Ok(LeaseEnvelope {
        installation_id,
        expiration,
        executor_key_id,
    })
}

/// Parse one bounded plaintext object, rejecting duplicate keys at every depth and non-exact schemas.
pub fn parse_plaintext(input: &str, max_plaintext_len: usize) -> Result<LeasePlaintext, String> {
    if input.len() > max_plaintext_len {
        return Err("plaintext too long".into());
    }
    let mut deserializer = serde_json::Deserializer::from_str(input);
    let value = NoDuplicates
        .deserialize(&mut deserializer)
        .map_err(|e| e.to_string())?;
    deserializer.end().map_err(|e| e.to_string())?;
    let object = value
        .as_object()
        .ok_or_else(|| "lease plaintext must be an object".to_string())?;
    let active = object
        .get("active")
        .ok_or_else(|| "missing active".to_string())?
        .as_bool()
        .ok_or_else(|| "active must be a boolean".to_string())?;
    let required: &[&str] = if active {
        &[
            "v",
            "origin",
            "transport",
            "endpoint",
            "generation",
            "active",
            "subscriptions",
        ]
    } else {
        &["v", "origin", "generation", "active"]
    };
    // v1 stays exactly as it shipped; only an active v2 lease may carry
    // `skip_aware`.
    let v2 = object.get("v").and_then(Value::as_u64) == Some(2);
    let optional: &[&str] = if active && v2 { &["skip_aware"] } else { &[] };
    if let Some(key) = required.iter().find(|key| !object.contains_key(**key)) {
        return Err(format!("missing {key}"));
    }
    if let Some(key) = object
        .keys()
        .find(|key| !required.contains(&key.as_str()) && !optional.contains(&key.as_str()))
    {
        return Err(format!("unknown field: {key}"));
    }
    serde_json::from_value(value).map_err(|e| format!("invalid lease schema: {e}"))
}

/// The subscriptions a lease stores for matching, and its group opt-in. The
/// stored form never carries `groups`: a relay that predates the opt-in
/// parses stored subscriptions with unknown keys refused, so it must find
/// only keys it knows after a rollback or beside newer pods.
pub(crate) fn stored_subscriptions(
    subscriptions: &[Subscription],
) -> Result<(Value, bool), String> {
    let groups = subscriptions.iter().any(Subscription::opts_into_groups);
    let stored: Vec<Subscription> = subscriptions
        .iter()
        .cloned()
        .map(|sub| Subscription {
            groups: None,
            ..sub
        })
        .collect();
    let stored = serde_json::to_value(stored).map_err(|_| "invalid subscriptions".to_string())?;
    Ok((stored, groups))
}

/// Validate a parsed v1 or v2 plaintext against the server-resolved descriptor policy.
pub fn validate_plaintext(body: &LeasePlaintext, limits: &LeaseLimits<'_>) -> Result<(), String> {
    if !matches!(body.v, 1 | 2) {
        return Err("unsupported version".into());
    }
    if body.generation == 0 || body.generation > MAX_SAFE_JSON_INTEGER {
        return Err("generation must be a positive safe integer".into());
    }
    if body.origin != limits.expected_origin {
        return Err("origin mismatch".into());
    }
    check_string(&body.origin, limits.max_string_len)?;

    if !body.active {
        if body.transport.is_some() || body.endpoint.is_some() || body.subscriptions.is_some() {
            return Err("inactive lease must use minimal schema".into());
        }
        return Ok(());
    }

    let transport = body.transport.as_deref().ok_or("missing transport")?;
    let endpoint = body.endpoint.as_deref().ok_or("missing endpoint")?;
    let subscriptions = body.subscriptions.as_ref().ok_or("missing subscriptions")?;
    if transport != limits.transport {
        return Err("transport mismatch".into());
    }
    if endpoint.is_empty() || endpoint.len() > limits.max_endpoint_len {
        return Err("invalid endpoint length".into());
    }
    check_string(transport, limits.max_string_len)?;
    check_string(endpoint, limits.max_endpoint_len)?;
    if subscriptions.is_empty() || subscriptions.len() > limits.max_subscriptions {
        return Err("subscription quota exceeded".into());
    }
    for subscription in subscriptions {
        validate_subscription(subscription, limits)?;
    }
    // The group opt-in is the whole lease's (see `Subscription::groups`).
    if subscriptions.iter().any(Subscription::opts_into_groups)
        && !subscriptions.iter().all(Subscription::opts_into_groups)
    {
        return Err("groups must be set on every subscription of a lease or none".into());
    }
    Ok(())
}

fn validate_subscription(sub: &Subscription, limits: &LeaseLimits<'_>) -> Result<(), String> {
    if !limits.supported_classes.contains(&sub.class.as_str()) {
        return Err("class not supported".into());
    }
    validate_filter(&sub.filter, limits, true)?;
    if sub.ignore.len() > limits.max_ignore {
        return Err("ignore quota exceeded".into());
    }
    for filter in &sub.ignore {
        // Ignore filters can only subtract from an already-positive match.
        validate_filter(filter, limits, false)?;
    }
    if sub.suppress.as_ref().is_some_and(|s| s.p_tags_max == 0) {
        return Err("p_tags_max must be positive".into());
    }
    if sub.groups.is_some() && !limits.groups {
        // Without the switch the key is refused as any unknown key is, the
        // way a relay that predates groups refuses it, whichever its value.
        return Err(
            "invalid lease schema: unknown field `groups`, expected one of \
             `filter`, `class`, `ignore`, `suppress`"
                .into(),
        );
    }
    if sub.groups == Some(None) {
        return Err("groups must be true or false".into());
    }
    if sub.opts_into_groups()
        && !sub
            .suppress
            .as_ref()
            .is_some_and(|s| s.p_tags_max <= GROUP_P_TAGS_MAX)
    {
        return Err(format!(
            "groups requires suppress.p_tags_max of at most {GROUP_P_TAGS_MAX}"
        ));
    }
    Ok(())
}

fn validate_filter(
    filter: &Map<String, Value>,
    limits: &LeaseLimits<'_>,
    require_narrowing: bool,
) -> Result<(), String> {
    const ALLOWED: &[&str] = &["kinds", "authors", "#p", "#h", "#e"];
    if let Some(key) = filter.keys().find(|key| !ALLOWED.contains(&key.as_str())) {
        return Err(format!("filter member not permitted: {key}"));
    }
    let kinds = string_or_integer_array(filter, "kinds", limits.max_kinds, true)?;
    let kinds: Vec<u64> = kinds
        .iter()
        .map(|value| {
            value
                .as_u64()
                .ok_or_else(|| "kind must be an integer".to_string())
        })
        .collect::<Result<_, _>>()?;
    if kinds.iter().any(|kind| !limits.push_kinds.contains(kind)) {
        return Err("kind not push-eligible".into());
    }
    let authors = optional_string_array(filter, "authors", limits.max_authors)?;
    let p = optional_string_array(filter, "#p", limits.max_tag_values)?;
    let h = optional_string_array(filter, "#h", limits.max_h)?;
    let e = optional_string_array(filter, "#e", limits.max_tag_values)?;
    if require_narrowing && authors.is_none() && p.is_none() && h.is_none() {
        return Err("lease filter not narrowed".into());
    }
    for value in authors.into_iter().flatten() {
        check_exact_hex(value, "author")?;
    }
    for value in p.into_iter().flatten() {
        check_exact_hex(value, "p tag")?;
        if value != limits.author_hex {
            return Err("p-tag must be self".into());
        }
    }
    for value in h.into_iter().flatten() {
        check_string(value, limits.max_string_len)?;
        let uuid = uuid::Uuid::parse_str(value).map_err(|_| "invalid h tag".to_string())?;
        if uuid.get_version_num() != 4 || uuid.to_string() != *value {
            return Err("invalid h tag".into());
        }
    }
    for value in e.into_iter().flatten() {
        check_exact_hex(value, "e tag")?;
    }
    Ok(())
}

fn string_or_integer_array<'a>(
    filter: &'a Map<String, Value>,
    key: &str,
    max: usize,
    required: bool,
) -> Result<&'a Vec<Value>, String> {
    let Some(value) = filter.get(key) else {
        return if required {
            Err(format!("missing {key}"))
        } else {
            Err("internal optional-array misuse".into())
        };
    };
    let values = value
        .as_array()
        .ok_or_else(|| format!("{key} must be an array"))?;
    if values.is_empty() || values.len() > max {
        return Err(format!("invalid {key} count"));
    }
    Ok(values)
}

fn optional_string_array<'a>(
    filter: &'a Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<Vec<&'a str>>, String> {
    let Some(value) = filter.get(key) else {
        return Ok(None);
    };
    let values = value
        .as_array()
        .ok_or_else(|| format!("{key} must be an array"))?;
    if values.is_empty() || values.len() > max {
        return Err(format!("invalid {key} count"));
    }
    values
        .iter()
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| format!("{key} values must be strings"))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

fn check_exact_hex(value: &str, label: &str) -> Result<(), String> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(format!("non-exact match value for {label}"));
    }
    Ok(())
}

fn check_string(value: &str, max: usize) -> Result<(), String> {
    if value.is_empty() || value.len() > max {
        return Err("invalid string length".into());
    }
    Ok(())
}

struct NoDuplicates;

impl<'de> DeserializeSeed<'de> for NoDuplicates {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(NoDuplicatesVisitor)
    }
}

struct NoDuplicatesVisitor;

impl<'de> Visitor<'de> for NoDuplicatesVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON value without duplicate object keys")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }
    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }
    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Number(value.into()))
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite number"))
    }
    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.into()))
    }
    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_some<D: serde::Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        NoDuplicates.deserialize(d)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element_seed(NoDuplicates)? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        let mut seen = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(de::Error::custom(format!("duplicate object key: {key}")));
            }
            values.insert(key, map.next_value_seed(NoDuplicates)?);
        }
        Ok(Value::Object(values))
    }
}

/// A lease rejection is either caller-correctable protocol validation or a
/// transient/internal dependency failure that must remain retryable.
#[derive(Debug)]
pub enum AcceptError {
    Validation(String),
    Internal(String),
}

impl From<String> for AcceptError {
    fn from(reason: String) -> Self {
        Self::Validation(reason)
    }
}

/// Fully validate, provision, and atomically persist one kind:30350 lease.
pub async fn accept(
    tenant: &buzz_core::TenantContext,
    state: &std::sync::Arc<crate::state::AppState>,
    event: &Event,
    now: i64,
) -> Result<buzz_db::push::AcceptLeaseOutcome, AcceptError> {
    const MAX_LEASE_TTL: i64 = 30 * 24 * 60 * 60;
    const ALLOWED_SKEW: i64 = 120;
    const MAX_CONTENT: usize = 65_536;
    const MAX_PLAINTEXT: usize = 32_768;
    const MAX_ACTIVE_LEASES: i64 = 16;
    if !state.config.push_enabled {
        return Err(AcceptError::Validation("push not supported".to_string()));
    }
    let envelope = validate_envelope(event, now, ALLOWED_SKEW, MAX_LEASE_TTL, MAX_CONTENT)?;
    if envelope.executor_key_id != state.config.push_executor_key_id {
        return Err(AcceptError::Validation("unknown executor key".to_string()));
    }
    let plaintext = nostr::nips::nip44::decrypt(
        state.relay_keypair.secret_key(),
        &event.pubkey,
        &event.content,
    )
    .map_err(|_| "invalid encrypted content".to_string())?;
    let body = parse_plaintext(&plaintext, MAX_PLAINTEXT)?;
    let origin = canonical_origin(&state.config.relay_url, tenant.host())?;
    let author_hex = event.pubkey.to_hex();
    let limits = LeaseLimits {
        expected_origin: &origin,
        author_hex: &author_hex,
        transport: "apns",
        supported_classes: &["default"],
        push_kinds: PUSH_KINDS,
        max_subscriptions: 16,
        max_kinds: 16,
        max_authors: 20,
        max_h: 50,
        max_tag_values: 20,
        max_ignore: 8,
        max_endpoint_len: 4096,
        max_string_len: 512,
        groups: state.config.mentionable_groups,
    };
    validate_plaintext(&body, &limits)?;
    let generation =
        i64::try_from(body.generation).map_err(|_| "invalid generation".to_string())?;
    let version = buzz_db::push::LeaseVersion {
        source_event_id: event.id.as_bytes(),
        source_created_at: event.created_at.as_secs() as i64,
        generation,
        expires_at: envelope.expiration,
    };
    let endpoint_hash;
    let subscriptions;
    let capability;
    let active = if body.active {
        let endpoint = body
            .endpoint
            .as_deref()
            .ok_or_else(|| "active lease is missing endpoint".to_string())?;
        let body_subscriptions = body
            .subscriptions
            .as_ref()
            .ok_or_else(|| "active lease is missing subscriptions".to_string())?;
        endpoint_hash = sha2::Sha256::digest(endpoint.as_bytes()).to_vec();
        let max_class = body_subscriptions
            .iter()
            .map(|sub| sub.class.as_str())
            .max_by_key(|class| class_rank(class))
            .ok_or_else(|| "active lease has no subscriptions".to_string())?;
        capability = endpoint.to_owned();
        // The opt-in is stored in its own column, never in `subscriptions`:
        // a relay that predates it refuses unknown keys there, so a rollback
        // would fail every job that reached the lease.
        let groups;
        (subscriptions, groups) = stored_subscriptions(body_subscriptions)?;
        Some(buzz_db::push::ActiveLease {
            endpoint_hash: &endpoint_hash,
            endpoint_grant: &capability,
            max_class,
            subscriptions: &subscriptions,
            skip_aware: body.skip_aware,
            groups,
        })
    } else {
        None
    };
    state
        .db
        .accept_push_lease_event(
            buzz_db::Scope::User(tenant.community(), event.pubkey),
            event,
            &envelope.installation_id,
            version,
            active,
            MAX_ACTIVE_LEASES,
        )
        .await
        .map_err(|_| AcceptError::Internal("lease persistence failed".to_string()))
}

fn class_rank(_: &str) -> u8 {
    1
}

fn canonical_origin(relay_url: &str, host: &str) -> Result<String, String> {
    let scheme = if relay_url.starts_with("wss://") {
        "wss"
    } else if relay_url.starts_with("ws://") {
        "ws"
    } else {
        return Err("invalid relay URL".to_string());
    };
    if host.is_empty() {
        return Err("invalid tenant host".to_string());
    }
    Ok(format!("{scheme}://{host}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    fn event(tags: Vec<Tag>) -> Event {
        EventBuilder::new(Kind::Custom(KIND_PUSH_LEASE as u16), "ciphertext")
            .tags(tags)
            .custom_created_at(Timestamp::from(1_000_u64))
            .sign_with_keys(&Keys::generate())
            .unwrap()
    }

    #[test]
    fn envelope_rejects_extra_and_duplicate_tags() {
        let base = vec![
            Tag::parse(["d", "installation"]).unwrap(),
            Tag::parse(["expiration", "1100"]).unwrap(),
            Tag::parse(["exec", "key"]).unwrap(),
        ];
        assert!(validate_envelope(&event(base.clone()), 1_000, 10, 200, 100).is_ok());
        let mut duplicate = base.clone();
        duplicate.push(Tag::parse(["d", "other"]).unwrap());
        assert_eq!(
            validate_envelope(&event(duplicate), 1_000, 10, 200, 100).unwrap_err(),
            "duplicate d tag"
        );
        let mut extra = base;
        extra.push(Tag::parse(["p", "secret"]).unwrap());
        assert_eq!(
            validate_envelope(&event(extra), 1_000, 10, 200, 100).unwrap_err(),
            "unexpected public tag: p"
        );
    }

    #[test]
    fn envelope_rejects_wrong_kind() {
        let event = EventBuilder::new(Kind::TextNote, "ciphertext")
            .tags([
                Tag::parse(["d", "installation"]).unwrap(),
                Tag::parse(["expiration", "1100"]).unwrap(),
                Tag::parse(["exec", "key"]).unwrap(),
            ])
            .custom_created_at(Timestamp::from(1_000_u64))
            .sign_with_keys(&Keys::generate())
            .unwrap();
        assert_eq!(
            validate_envelope(&event, 1_000, 10, 200, 100).unwrap_err(),
            "wrong event kind"
        );
    }

    #[test]
    fn parser_rejects_duplicate_keys_at_any_depth() {
        let top = r##"{"v":1,"v":1,"origin":"o","generation":1,"active":false}"##;
        assert!(parse_plaintext(top, 1024)
            .unwrap_err()
            .contains("duplicate object key: v"));
        let nested = r##"{"v":1,"origin":"o","generation":1,"active":true,"transport":"apns","endpoint":"e","subscriptions":[{"filter":{"kinds":[9],"kinds":[7],"#p":["aa"]},"class":"default"}]}"##;
        assert!(parse_plaintext(nested, 4096)
            .unwrap_err()
            .contains("duplicate object key: kinds"));
    }

    #[test]
    fn inactive_schema_is_minimal() {
        assert_eq!(
            parse_plaintext(
                r##"{"v":1,"origin":"o","generation":1,"active":false,"endpoint":"x"}"##,
                1024,
            )
            .unwrap_err(),
            "unknown field: endpoint"
        );
    }

    /// An active v2 lease may say it is skip-aware (NIP-PL `skip_aware`);
    /// v1 stays exactly as it shipped and rejects the member, and a lease
    /// without it parses as before and is not skip-aware. An inactive lease
    /// keeps its minimal schema, the member must be a boolean, and no other
    /// version is accepted. Mutations: let v1 carry the member → RED; drop it
    /// from v2's optional list → RED; allow it on an inactive lease → RED;
    /// default it to true → RED; accept any version → RED.
    #[test]
    fn active_v2_leases_may_say_they_are_skip_aware() {
        let lease = |v: u8, extra: &str| {
            format!(
                r##"{{"v":{v},"origin":"o","generation":1,"active":true,"transport":"apns","endpoint":"token","subscriptions":[]{extra}}}"##
            )
        };
        let skip_aware = |body: &str| parse_plaintext(body, 4096).map(|lease| lease.skip_aware);
        assert_eq!(skip_aware(&lease(1, "")), Ok(false), "v1 lease");
        assert_eq!(skip_aware(&lease(2, "")), Ok(false), "v2 lease without it");
        assert_eq!(skip_aware(&lease(2, r#","skip_aware":true"#)), Ok(true));
        assert_eq!(skip_aware(&lease(2, r#","skip_aware":false"#)), Ok(false));
        assert_eq!(
            skip_aware(&lease(1, r#","skip_aware":true"#)),
            Err("unknown field: skip_aware".to_string()),
            "v1 is unchanged"
        );
        assert!(
            skip_aware(&lease(2, r#","skip_aware":"yes""#))
                .unwrap_err()
                .starts_with("invalid lease schema"),
            "a non-boolean is rejected"
        );
        assert_eq!(
            parse_plaintext(
                r##"{"v":2,"origin":"o","generation":1,"active":false,"skip_aware":true}"##,
                1024,
            )
            .unwrap_err(),
            "unknown field: skip_aware"
        );
        let version = |v: u8| {
            let body = parse_plaintext(
                &format!(r##"{{"v":{v},"origin":"o","generation":1,"active":false}}"##),
                1024,
            )
            .expect("inactive lease parses");
            validate_plaintext(&body, &limits())
        };
        assert_eq!(version(1), Ok(()));
        assert_eq!(version(2), Ok(()));
        assert_eq!(version(3), Err("unsupported version".to_string()));
    }

    /// The stored subscriptions of an opted-in lease carry no `groups` key,
    /// so they parse under the subscription schema of a relay that predates
    /// it (unknown keys refused); the opt-in comes back separately.
    /// Mutation: store the subscriptions as received → RED.
    #[test]
    fn stored_subscriptions_leave_the_opt_in_out() {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct OlderSubscription {
            filter: Map<String, Value>,
            class: String,
            #[serde(default)]
            ignore: Vec<Map<String, Value>>,
            suppress: Option<Suppress>,
        }
        let received: Vec<Subscription> = serde_json::from_value(serde_json::json!([{
            "filter": {"kinds": [9]}, "class": "default",
            "groups": true, "suppress": {"p_tags_max": 20},
        }]))
        .unwrap();
        let (stored, groups) = stored_subscriptions(&received).unwrap();
        assert!(groups);
        assert!(!stored.to_string().contains("groups"), "{stored}");
        serde_json::from_value::<Vec<OlderSubscription>>(stored).expect("an older relay reads it");
        let (_, groups) = stored_subscriptions(&[Subscription {
            groups: Some(Some(false)),
            ..received[0].clone()
        }])
        .unwrap();
        assert!(!groups);
    }

    /// `groups` is accepted only where the relay advertises
    /// `buzz-push-groups`, with a `p_tags_max` of at most 20, on every
    /// subscription of the lease or none.
    /// Mutations: drop any of the three checks → RED.
    #[test]
    fn groups_needs_the_advertisement_a_bounded_limit_and_the_whole_lease() {
        let sub = |groups: Option<Value>, max: Option<u64>| -> Value {
            let mut sub = serde_json::json!({
                "filter": {"kinds": [9], "#p": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]},
                "class": "default",
            });
            if let Some(groups) = groups {
                sub["groups"] = groups;
            }
            if let Some(max) = max {
                sub["suppress"] = serde_json::json!({"p_tags_max": max});
            }
            sub
        };
        let lease = |subs: Vec<Value>| -> LeasePlaintext {
            parse_plaintext(
                &serde_json::json!({
                    "v": 1, "origin": "o", "generation": 1, "active": true,
                    "transport": "apns", "endpoint": "token", "subscriptions": subs,
                })
                .to_string(),
                4096,
            )
            .unwrap()
        };
        let mut on = limits();
        on.groups = true;
        let mut off = limits();
        off.groups = false;
        assert!(
            validate_plaintext(&lease(vec![sub(Some(Value::Bool(true)), Some(20))]), &on).is_ok()
        );
        assert!(validate_plaintext(&lease(vec![sub(None, None)]), &off).is_ok());
        assert_eq!(
            validate_plaintext(&lease(vec![sub(Some(Value::Bool(true)), Some(20))]), &off)
                .unwrap_err(),
            REFUSED_AS_UNKNOWN
        );
        for max in [None, Some(21)] {
            assert!(
                validate_plaintext(&lease(vec![sub(Some(Value::Bool(true)), max)]), &on)
                    .unwrap_err()
                    .contains("p_tags_max of at most 20")
            );
        }
        // With the switch on, a present key must be a boolean: null is refused.
        assert_eq!(
            validate_plaintext(&lease(vec![sub(Some(Value::Null), Some(20))]), &on).unwrap_err(),
            "groups must be true or false"
        );
        // A non-boolean never parses.
        assert!(parse_plaintext(
            &serde_json::json!({
                "v": 1, "origin": "o", "generation": 1, "active": true,
                "transport": "apns", "endpoint": "token",
                "subscriptions": [sub(Some(Value::String("yes".into())), Some(20))],
            })
            .to_string(),
            4096,
        )
        .is_err());
        assert_eq!(
            validate_plaintext(
                &lease(vec![sub(Some(Value::Bool(true)), Some(5)), sub(None, None)]),
                &on
            )
            .unwrap_err(),
            "groups must be set on every subscription of a lease or none"
        );
    }

    /// What a relay without groups says of the key (unknown keys refused).
    const REFUSED_AS_UNKNOWN: &str = "invalid lease schema: unknown field `groups`, expected one of `filter`, `class`, `ignore`, `suppress`";

    /// With the switch off, `groups` is refused as an unknown field whenever
    /// the key is present (true, false or null), with the error a relay that
    /// predates groups gives. With it on, an explicit `false` is the same as
    /// leaving the key out, and null is refused.
    /// Mutations: treat an explicit `false` or null as absent, or refuse only
    /// `true` → RED.
    #[test]
    fn with_the_switch_off_groups_is_refused_as_an_unknown_field_whatever_its_value() {
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct OlderSubscription {
            filter: Map<String, Value>,
            class: String,
            #[serde(default)]
            ignore: Vec<Map<String, Value>>,
            suppress: Option<Suppress>,
        }
        #[derive(Debug, serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct OlderLease {
            v: u64,
            origin: String,
            generation: u64,
            active: bool,
            transport: Option<String>,
            endpoint: Option<String>,
            subscriptions: Option<Vec<OlderSubscription>>,
        }
        let body = |groups: Option<Value>| -> String {
            let mut sub = serde_json::json!({
                "filter": {"kinds": [9], "#p": ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]},
                "class": "default", "suppress": {"p_tags_max": 20},
            });
            if let Some(groups) = groups {
                sub["groups"] = groups;
            }
            serde_json::json!({
                "v": 1, "origin": "o", "generation": 1, "active": true,
                "transport": "apns", "endpoint": "token", "subscriptions": [sub],
            })
            .to_string()
        };
        let mut off = limits();
        off.groups = false;
        let mut on = limits();
        on.groups = true;
        for groups in [
            Some(Value::Bool(false)),
            Some(Value::Bool(true)),
            Some(Value::Null),
        ] {
            let sent = body(groups.clone());
            let older =
                serde_json::from_value::<OlderLease>(serde_json::from_str::<Value>(&sent).unwrap())
                    .unwrap_err();
            assert_eq!(format!("invalid lease schema: {older}"), REFUSED_AS_UNKNOWN);
            let parsed = parse_plaintext(&sent, 4096).unwrap();
            assert_eq!(
                validate_plaintext(&parsed, &off).unwrap_err(),
                REFUSED_AS_UNKNOWN,
                "groups: {groups:?}"
            );
        }
        let omitted = parse_plaintext(&body(None), 4096).unwrap();
        assert!(validate_plaintext(&omitted, &off).is_ok());
        let explicit_false = parse_plaintext(&body(Some(Value::Bool(false))), 4096).unwrap();
        assert!(validate_plaintext(&explicit_false, &on).is_ok());
        let null = parse_plaintext(&body(Some(Value::Null)), 4096).unwrap();
        assert_eq!(
            validate_plaintext(&null, &on).unwrap_err(),
            "groups must be true or false"
        );
    }

    #[test]
    fn legacy_application_selector_is_rejected() {
        let body = r#"{"v":1,"origin":"o","generation":1,"active":true,"app_profile":"legacy","transport":"apns","endpoint":"token","subscriptions":[]}"#;
        assert_eq!(
            parse_plaintext(body, 4096).unwrap_err(),
            "unknown field: app_profile"
        );
    }

    fn limits<'a>() -> LeaseLimits<'a> {
        LeaseLimits {
            expected_origin: "o",
            author_hex: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            transport: "apns",
            supported_classes: &["default"],
            push_kinds: &[9],
            max_subscriptions: 4,
            max_kinds: 4,
            max_authors: 4,
            max_h: 4,
            max_tag_values: 4,
            max_ignore: 2,
            max_endpoint_len: 128,
            max_string_len: 128,
            groups: true,
        }
    }

    #[test]
    fn migration_trigger_allowlist_matches_advertised_push_kinds() {
        let kinds = PUSH_KINDS
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let predicate = format!("NEW.kind IN ({kinds})");
        let migration = include_str!("../../../../migrations/0040_push_message_kinds.sql");
        assert!(
            migration.contains(&predicate),
            "migration trigger must use PUSH_KINDS exactly: {predicate}"
        );
    }

    #[test]
    fn active_filter_requires_narrowing_and_self_p_tag() {
        let body = parse_plaintext(r##"{"v":1,"origin":"o","generation":1,"active":true,"transport":"apns","endpoint":"token","subscriptions":[{"filter":{"kinds":[9]},"class":"default"}]}"##, 4096).unwrap();
        assert_eq!(
            validate_plaintext(&body, &limits()).unwrap_err(),
            "lease filter not narrowed"
        );
    }

    #[test]
    fn transport_and_positive_generation_are_enforced() {
        let body = parse_plaintext(r##"{"v":1,"origin":"o","generation":1,"active":true,"transport":"fcm","endpoint":"token","subscriptions":[{"filter":{"kinds":[9],"#p":["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]},"class":"default"}]}"##, 4096).unwrap();
        assert_eq!(
            validate_plaintext(&body, &limits()).unwrap_err(),
            "transport mismatch"
        );

        let body = parse_plaintext(
            r##"{"v":1,"origin":"o","generation":0,"active":false}"##,
            4096,
        )
        .unwrap();
        assert_eq!(
            validate_plaintext(&body, &limits()).unwrap_err(),
            "generation must be a positive safe integer"
        );
    }

    #[test]
    fn h_uses_its_advertised_limit_not_the_generic_tag_limit() {
        let body = parse_plaintext(r##"{"v":1,"origin":"o","generation":1,"active":true,"transport":"apns","endpoint":"token","subscriptions":[{"filter":{"kinds":[9],"#h":["123e4567-e89b-42d3-a456-426614174000","123e4567-e89b-42d3-a456-426614174001"]},"class":"default"}]}"##, 4096).unwrap();
        let mut limits = limits();
        limits.max_h = 2;
        limits.max_tag_values = 1;
        assert!(validate_plaintext(&body, &limits).is_ok());
    }

    #[test]
    fn canonical_origin_preserves_server_resolved_authority() {
        assert_eq!(
            canonical_origin("wss://relay.example", "tenant.example:8443").unwrap(),
            "wss://tenant.example:8443"
        );
        assert_eq!(
            canonical_origin("ws://relay.example", "[::1]:3000").unwrap(),
            "ws://[::1]:3000"
        );
        assert!(canonical_origin("https://relay.example", "tenant.example").is_err());
        assert!(canonical_origin("wss://relay.example", "").is_err());
    }
}
