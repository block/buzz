//! Whether a message earns a person's attention.
//!
//! A message that earns attention can make a conversation unread, count as a
//! mention, pull the people it tags or answers into its thread and bring back
//! a hidden DM. A message that earns no attention is still stored, delivered
//! and shown. Thread unread state is independent of this rule.
//!
//! The signed `["audience","agents"]` tag excludes a message from activity
//! even when it tags a person. Any other audience, or none, is for everyone.
//!
//! With agents-only push filtering enabled, opted-in leases skip these
//! messages unless they mention the reader. Agents-only thread titles stay
//! quiet even with a mention. See `docs/buzz-v1-activity.md#push`.
//!
//! The `/buzz/v1` activity state and DM resurfacing ask this one function, so
//! they cannot drift apart. The stored-state reads in
//! `buzz-db` apply the same rule in SQL (`earns_attention_sql`), and a test
//! there holds the two to the same answers. The older `/api/feed` mention
//! and needs-action reads do not apply it yet.

use nostr::Event;

/// The tag name that says who a message is for.
pub const AUDIENCE_TAG: &str = "audience";
/// The [`AUDIENCE_TAG`] value for a message meant only for agents.
pub const AGENTS_AUDIENCE: &str = "agents";

/// Whether `event` earns a person's attention.
pub fn earns_attention(event: &Event) -> bool {
    !event.tags.iter().any(|tag| {
        let parts = tag.as_slice();
        parts.first().map(String::as_str) == Some(AUDIENCE_TAG)
            && parts.get(1).map(String::as_str) == Some(AGENTS_AUDIENCE)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn event(tags: &[&[&str]]) -> Event {
        let tags = tags
            .iter()
            .map(|parts| Tag::parse(parts.iter().copied()).expect("tag"));
        EventBuilder::new(Kind::Custom(9), "hi")
            .tags(tags)
            .sign_with_keys(&Keys::generate())
            .expect("sign")
    }

    #[test]
    fn only_an_agents_audience_is_quiet() {
        assert!(earns_attention(&event(&[])));
        assert!(earns_attention(&event(&[&["audience", "details"]])));
        assert!(earns_attention(&event(&[&["audience"]])));
        assert!(earns_attention(&event(&[&["audience", "Agents"]])));
        assert!(earns_attention(&event(&[&["Audience", "agents"]])));
        assert!(earns_attention(&event(&[&["p", "agents"]])));
        assert!(!earns_attention(&event(&[&["audience", "agents"]])));
        assert!(!earns_attention(&event(&[
            &["audience", "details"],
            &["audience", "agents"],
        ])));
        assert!(!earns_attention(&event(&[
            &["p", &"a".repeat(64)],
            &["audience", "agents", "extra"],
        ])));
    }
}
