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
