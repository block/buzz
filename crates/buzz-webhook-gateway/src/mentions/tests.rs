use super::*;
use nostr::Keys;

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}

#[test]
fn classify_keeps_pubkeys_and_npubs_and_counts_the_rest_as_invalid() {
    let k = Keys::generate().public_key();
    let npub = nostr::ToBech32::to_bech32(&k).unwrap();
    let entries = classify(&strings(&[
        &k.to_hex(),
        &npub,
        &k.to_hex().to_ascii_uppercase(),
        "@Alice",
        "alice",
        "two words",
        "",
        "npub1notvalid",
    ]));
    assert_eq!(entries.keys, vec![k]);
    assert_eq!(entries.invalid, 5);
}

#[test]
fn classify_accepts_uniform_case_npubs_and_rejects_mixed_case() {
    let k = Keys::generate().public_key();
    let lower = nostr::ToBech32::to_bech32(&k).unwrap();
    let upper = lower.to_ascii_uppercase();
    let letter = (5..lower.len())
        .find(|&i| lower.as_bytes()[i].is_ascii_lowercase())
        .unwrap();
    let mut mixed = lower.clone();
    mixed.replace_range(
        letter..=letter,
        &lower[letter..=letter].to_ascii_uppercase(),
    );
    assert_ne!(mixed, lower);

    let entries = classify(&strings(&[&lower, &upper]));
    assert_eq!((entries.keys, entries.invalid), (vec![k], 0));
    let entries = classify(&strings(&[&mixed, &format!("Npub1{}", &lower[5..])]));
    assert_eq!((entries.keys.len(), entries.invalid), (0, 2));
}

#[test]
fn classify_counts_keys_off_the_curve_as_invalid() {
    let (first, second) = (Keys::generate().public_key(), Keys::generate().public_key());
    let zero = "0".repeat(64);
    let five = format!("{:064x}", 5);
    // Both parse, so only the curve check can reject them.
    let npub = nostr::ToBech32::to_bech32(&PublicKey::from_hex(&zero).unwrap()).unwrap();
    assert!(PublicKey::from_hex(&five).is_ok());
    assert!(PublicKey::from_bech32(&npub).is_ok());

    let entries = classify(&strings(&[
        &first.to_hex(),
        &zero,
        &five,
        &npub,
        &nostr::ToBech32::to_bech32(&second).unwrap(),
    ]));
    assert_eq!(entries.keys, vec![first, second]);
    assert_eq!(entries.invalid, 3);
}
