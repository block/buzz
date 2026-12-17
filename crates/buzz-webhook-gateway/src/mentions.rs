//! Who a delivery notifies. `mentions_expr` yields strings; each one names a
//! person by pubkey or `npub`, and becomes the `p` tag that makes Buzz clients
//! notify that person.
use nostr::{FromBech32, PublicKey};

/// The entries of one `mentions_expr` result.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Entries {
    /// Pubkeys and `npub`s, in order, without repeats.
    pub keys: Vec<PublicKey>,
    /// Entries that are neither a pubkey nor an `npub`.
    pub invalid: usize,
}

/// Parse `values` as 64-character hex pubkeys or `npub`s. Anything else counts
/// as invalid.
pub fn classify(values: &[String]) -> Entries {
    let mut entries = Entries::default();
    for value in values {
        let value = value.trim();
        let key = if value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
            PublicKey::from_hex(value).ok()
        } else if value
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("npub1"))
        {
            PublicKey::from_bech32(value).ok()
        } else {
            None
        };
        match key {
            Some(key) if !entries.keys.contains(&key) => entries.keys.push(key),
            Some(_) => {}
            None => entries.invalid += 1,
        }
    }
    entries
}

#[cfg(test)]
mod tests;
