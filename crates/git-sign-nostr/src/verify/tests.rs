use nostr::hashes::{sha256, Hash};
use nostr::secp256k1::Keypair;

use super::*;

// NIP-GS test vectors: agent secret 0x03, owner secret 0x01.
const PK: &str = "f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";
const OWNER: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
const SIG: &str = "c35062148d95b820068c18ab9cf69a8dd2322c606890366d084df7617570b96b7a1aca0a8fcabb2eb4032ebbdf5b43e6bf8633e0d85bcecce28a9e08705b875f";
const OA_SIG: &str = "15592857980b8656ff50303d86acaffcbda397b9c0bb40aebd2fb87a723e466fdb1a74404d39f9eb7ac220b4f2e061f27523f1af24cbdf991cf42ff9b47034c0";
const OWNER_SIG: &str = "54b97dfd2b7d61c1bc1b5facab9d12a991fe0ac3dcb9044b3176f63bebb6f67340eb0ad866f2d5568b78b58ba234ee9f490f8c41e64a949c200315801520ed25";
const PAYLOAD: &[u8] = b"tree 4b825dc642cb6eb9a060e54bf899d69f7cb46101\n\
author Test User <test@example.com> 1700000000 +0000\n\
committer Test User <test@example.com> 1700000000 +0000\n\
\n\
Initial commit";

fn armored(json: &str) -> String {
    super::super::armor(json.as_bytes())
}

fn spec_signature() -> String {
    armored(&format!(
        r#"{{"v":1,"pk":"{PK}","sig":"{SIG}","t":1700000000}}"#
    ))
}

fn spec_oa_signature() -> String {
    armored(&format!(
        r#"{{"v":1,"pk":"{PK}","sig":"{OA_SIG}","t":1700000000,"oa":["{OWNER}","","{OWNER_SIG}"]}}"#
    ))
}

/// Embed an armored signature as a `gpgsig` header after the committer line,
/// the way git writes it: the first line on the header, the rest indented.
fn signed_commit(payload: &[u8], armored: &str) -> Vec<u8> {
    let split = payload
        .windows(2)
        .position(|w| w == b"\n\n")
        .expect("payload has a message")
        + 1;
    let mut object = payload[..split].to_vec();
    object.extend_from_slice(b"gpgsig ");
    object.extend_from_slice(
        armored
            .trim_end_matches('\n')
            .replace('\n', "\n ")
            .as_bytes(),
    );
    object.push(b'\n');
    object.extend_from_slice(&payload[split..]);
    object
}

#[test]
fn spec_vector_verifies() {
    let verified = parse(spec_signature().as_bytes())
        .unwrap()
        .verify(PAYLOAD)
        .unwrap();
    assert_eq!(
        verified,
        Verified {
            signer: PublicKey::from_hex(PK).unwrap(),
            t: 1700000000,
            owner: None
        }
    );
}

#[test]
fn spec_owner_vector_verifies_with_a_valid_owner() {
    let verified = parse(spec_oa_signature().as_bytes())
        .unwrap()
        .verify(PAYLOAD)
        .unwrap();
    assert_eq!(verified.signer.to_hex(), PK);
    let owner = verified.owner.unwrap();
    assert_eq!(
        (owner.key.to_hex(), owner.status),
        (OWNER.to_string(), OwnerStatus::Valid)
    );
}

#[test]
fn a_changed_payload_is_a_bad_signature() {
    let rejection = parse(spec_signature().as_bytes())
        .unwrap()
        .verify(b"Initial commit")
        .unwrap_err();
    assert_eq!(rejection, Rejection::BadSignature { pk: PK.to_string() });
}

#[test]
fn a_non_canonical_envelope_is_malformed_with_its_key() {
    let json = format!(r#"{{"pk":"{PK}","v":1,"sig":"{SIG}","t":1700000000}}"#);
    let rejection = parse(armored(&json).as_bytes()).unwrap_err();
    assert!(
        matches!(&rejection, Rejection::Malformed { pk: Some(pk), .. } if pk == PK),
        "{rejection:?}"
    );
}

#[test]
fn oversized_and_non_utf8_signatures_are_malformed() {
    for input in [vec![b'a'; MAX_SIG_FILE + 1], vec![0xff, 0xfe]] {
        assert!(matches!(
            parse(&input),
            Err(Rejection::Malformed { pk: None, .. })
        ));
    }
}

#[test]
fn a_signed_commit_verifies_over_the_payload_git_signed() {
    let object = signed_commit(PAYLOAD, &spec_signature());
    assert_eq!(split_commit(&object).unwrap().0, PAYLOAD);
    assert_eq!(verify_commit(&object).unwrap().signer.to_hex(), PK);
}

#[test]
fn an_unsigned_commit_is_unsigned() {
    assert_eq!(verify_commit(PAYLOAD), Err(Rejection::Unsigned));
}

#[test]
fn a_changed_message_breaks_the_commit_signature() {
    let mut object = signed_commit(PAYLOAD, &spec_signature());
    object.push(b'!');
    assert_eq!(
        verify_commit(&object),
        Err(Rejection::BadSignature { pk: PK.to_string() })
    );
}

#[test]
fn a_gpgsig_line_in_the_message_is_payload() {
    // After the blank line everything is message, even text shaped like a
    // header, exactly as git reads it.
    let payload = [PAYLOAD, b"\n\ngpgsig not a header\n continued"].concat();
    let object = signed_commit(&payload, &spec_signature());
    assert_eq!(split_commit(&object).unwrap().0, payload);
}

#[test]
fn other_gpgsig_headers_are_dropped_from_the_payload() {
    let object = signed_commit(PAYLOAD, &spec_signature());
    let at = object.windows(7).position(|w| w == b"gpgsig ").unwrap();
    let with_sha256 = [&object[..at], b"gpgsig-sha256 one\n two\n", &object[at..]].concat();
    let (payload, signature) = split_commit(&with_sha256).unwrap();
    assert_eq!(payload, PAYLOAD);
    assert_eq!(signature, spec_signature().as_bytes());
}

#[test]
fn only_a_sha256_signature_is_unsigned_here() {
    let object = signed_commit(PAYLOAD, &spec_signature());
    let at = object.windows(7).position(|w| w == b"gpgsig ").unwrap();
    let object = [&object[..at], b"gpgsig-sha256 ", &object[at + 7..]].concat();
    assert_eq!(verify_commit(&object), Err(Rejection::Unsigned));
}

#[test]
fn two_gpgsig_headers_are_malformed() {
    let once = signed_commit(PAYLOAD, &spec_signature());
    let twice = signed_commit(&once, &spec_signature());
    assert!(matches!(
        verify_commit(&twice),
        Err(Rejection::Malformed { .. })
    ));
}

#[test]
fn a_header_only_commit_without_newline_is_split_without_panic() {
    for object in [&b"gpgsig x"[..], b"gpgsig", b"gpgsig \n \n", b"\n", b""] {
        let _ = verify_commit(object);
    }
}

/// Sign the spec payload as the spec agent with the given owner attestation.
fn sign_with_oa(oa: (&str, &str, &str)) -> String {
    let oa = (oa.0.to_string(), oa.1.to_string(), oa.2.to_string());
    let keypair = Keypair::from_seckey_str(
        SECP256K1,
        "0000000000000000000000000000000000000000000000000000000000000003",
    )
    .unwrap();
    let hash = compute_signing_hash(1700000000, Some(&oa), PAYLOAD);
    let sig = SECP256K1.sign_schnorr(&Message::from_digest(hash), &keypair);
    armored(&build_envelope(
        PK,
        &hex::encode(sig.serialize()),
        1700000000,
        Some(&oa),
    ))
}

fn owner_status(armored: &str) -> OwnerStatus {
    let verified = parse(armored.as_bytes()).unwrap().verify(PAYLOAD).unwrap();
    assert_eq!(verified.signer.to_hex(), PK, "the commit signature holds");
    verified.owner.unwrap().status
}

#[test]
fn a_forged_owner_attestation_still_verifies_the_signer_but_not_the_owner() {
    // OWNER_SIG authorizes the agent under empty conditions, not these.
    let status = owner_status(&sign_with_oa((OWNER, "kind=1", OWNER_SIG)));
    assert!(
        matches!(status, OwnerStatus::InvalidSignature(_)),
        "{status:?}"
    );
}

#[test]
fn an_expired_owner_attestation_is_reported_as_violated() {
    let conditions = "created_at<1600000000";
    let owner = Keypair::from_seckey_str(
        SECP256K1,
        "0000000000000000000000000000000000000000000000000000000000000001",
    )
    .unwrap();
    let digest = sha256::Hash::hash(format!("nostr:agent-auth:{PK}:{conditions}").as_bytes());
    let owner_sig = SECP256K1.sign_schnorr(&Message::from_digest(digest.to_byte_array()), &owner);
    let status = owner_status(&sign_with_oa((
        OWNER,
        conditions,
        &hex::encode(owner_sig.serialize()),
    )));
    assert!(
        matches!(status, OwnerStatus::ConditionsViolated(_)),
        "{status:?}"
    );
}

#[test]
fn an_object_over_the_payload_bound_is_malformed_before_it_is_split() {
    let mut object = signed_commit(PAYLOAD, &spec_signature());
    object.resize(MAX_PAYLOAD + 1, b'x');
    assert!(matches!(
        verify_commit(&object),
        Err(Rejection::Malformed { pk: None, .. })
    ));
}
