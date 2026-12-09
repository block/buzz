//! A signed precondition for a DM open or message addressed to one person.
use nostr::{Event, PublicKey};

/// Event tag requesting exact, active two-party DM membership.
pub const DM_RECIPIENT: &str = "dm-recipient";

/// Read a single, canonical hex public key, refusing malformed or ambiguous guards.
pub fn recipient(event: &Event) -> Result<Option<PublicKey>, &'static str> {
    let mut tags = event
        .tags
        .iter()
        .map(|tag| tag.as_slice())
        .filter(|tag| tag[0] == DM_RECIPIENT);
    let Some(tag) = tags.next() else {
        return Ok(None);
    };
    let invalid = "invalid dm-recipient tag";
    let [_, value] = tag else { return Err(invalid) };
    let key = PublicKey::from_hex(value).map_err(|_| invalid)?;
    if key.to_hex() != *value
        || key.xonly().is_err()
        || key == event.pubkey
        || tags.next().is_some()
    {
        return Err(invalid);
    }
    Ok(Some(key))
}
