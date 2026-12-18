//! Whether a message earns a person's attention.
//!
//! A message that earns attention can make a conversation unread, count as a
//! mention, pull the people it tags or answers into its thread and bring back
//! a hidden DM. One that does not is still stored, delivered and shown; it
//! only notifies no one. A thread's unread and push do not use the rule yet.
//!
//! Today the only input is the signed `["audience","agents"]` tag: a message
//! meant only for agents, such as coordination between them. It stays quiet
//! even when it tags a person, because agents use it exactly when people need
//! not look. Any other `audience` value, or none, is for everyone.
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
    tags_earn_attention(&event.tags)
}

/// Apply the attention rule to stored tags without loading message content.
pub fn tags_earn_attention(tags: &nostr::Tags) -> bool {
    !tags.iter().any(|tag| {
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
