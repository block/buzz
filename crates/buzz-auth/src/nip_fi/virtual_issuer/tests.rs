use super::*;
use crate::nip_fi::command::{CommandIssuerPolicy, CommandPolicyError};
use crate::nip_fi::config::{
    FreshnessClass, IssuerPolicy, IssuerPolicyError, TokenClass, MAX_ASSERTION_AGE_SECONDS,
    MAX_SKEW_SECONDS,
};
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
    let policy = VirtualIssuerPolicy::new(AUD_A.to_owned(), [client.public_key()]).expect("valid");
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
    let policy = VirtualIssuerPolicy::new(AUD_A.to_owned(), [owner.public_key()]).expect("valid");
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

    let verified =
        verify_virtual_issuer_event_at(&payload, &policy, now()).expect("verify delegated event");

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
    let ev = build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS - 10, NOW_SECS).unwrap();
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
    let ev =
        build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS - 300, NOW_SECS + 600).unwrap();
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
    let ev =
        build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS + 61, NOW_SECS + 200).unwrap();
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
    let ev =
        build_self_virtual_assertion_event(&client, AUD_A, NOW_SECS + 60, NOW_SECS + 200).unwrap();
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

    // 4. Hold the signed payload fixed. Only the delegation expires at T.
    let backdated_iat = NOW_SECS - 30;
    let wall_expired_t = NOW_SECS;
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
    let payload = encode_virtual_assertion_payload(&ev).unwrap();
    let before = now() - chrono::Duration::milliseconds(1);
    let verified = verify_virtual_issuer_event_at(&payload, &policy, before)
        .expect("delegation remains valid immediately before T");
    assert_eq!(verified.upstream_authority_deadline(), now());
    assert_eq!(
        verify_virtual_issuer_event_at(&payload, &policy, now()).unwrap_err(),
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

    let cmd_err =
        CommandIssuerPolicy::new(reserved, 60, vec!["admin-service".to_owned()], 16).unwrap_err();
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
