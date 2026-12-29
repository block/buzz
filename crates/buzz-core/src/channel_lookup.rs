//! The `buzz-channel-name` WebSocket extension. See NOSTR.md.

use nostr::{Alphabet, Event, Filter, Kind, PublicKey, SingleLetterTag};
use uuid::Uuid;

use crate::channel::{channel_type_from_group_state_tags, MAX_CHANNEL_NAME_CHARS};
use crate::kind::KIND_NIP29_GROUP_METADATA;

/// NIP-11 supported_extensions entry for this WebSocket REQ.
pub const EXTENSION: &str = "buzz-channel-name";
/// A definitive negative reply. An older relay can send an empty EOSE for
/// the marker, which must never be taken as evidence that a name is absent.
pub const NOT_FOUND: &str = "not-found: no matching listed channel";
/// More than one eligible channel has the requested name.
pub const AMBIGUOUS: &str = "invalid: ambiguous listed channel name";
const MARKER: &str = "buzz:channel-name";

/// Look up one exact listed channel name.
pub fn filter(name: &str, author: PublicKey) -> Filter {
    Filter::new()
        .kind(Kind::Custom(KIND_NIP29_GROUP_METADATA as u16))
        .author(author)
        .hashtag(MARKER)
        .custom_tag(SingleLetterTag::lowercase(Alphabet::N), name)
        .limit(2)
}

/// Recognize the reserved marker even on mixed or otherwise invalid requests.
pub fn has_marker(filter: &Filter) -> bool {
    // The marker by itself is also a legal channel label.
    filter
        .generic_tags
        .contains_key(&SingleLetterTag::lowercase(Alphabet::N))
        && filter
            .generic_tags
            .get(&SingleLetterTag::lowercase(Alphabet::T))
            .is_some_and(|values| values.contains(MARKER))
}

/// Only accept the exact query we know how to serve, including the relay key.
/// Never silently discard another predicate or widen the query.
pub fn parse(filters: &[Filter], author: PublicKey) -> Option<&str> {
    let [request] = filters else { return None };
    let name = request
        .generic_tags
        .get(&SingleLetterTag::lowercase(Alphabet::N))?
        .first()?;
    if name.is_empty() || name.contains('\0') || name.chars().count() > MAX_CHANNEL_NAME_CHARS {
        return None;
    }
    (*request == filter(name, author)).then_some(name.as_str())
}

/// Check the identity and visibility in kind:39000 independently of the
/// transport. The recipient must also verify the author and signature.
pub fn listed_channel_id(event: &Event, name: &str) -> Option<Uuid> {
    let tags = || event.tags.iter().map(|tag| tag.as_slice());
    let unique = |key: &str| {
        let mut matches = tags().filter(|tag| tag.first().is_some_and(|v| v == key));
        let value = matches.next()?.get(1)?;
        matches.next().is_none().then_some(value.as_str())
    };
    if u32::from(event.kind.as_u16()) != KIND_NIP29_GROUP_METADATA
        || !unique("name")?.eq_ignore_ascii_case(name)
        || !tags().any(|t| t.first().is_some_and(|v| v == "public"))
        || tags().any(|t| {
            matches!(
                t.first().map(String::as_str),
                Some("unlisted" | "private" | "closed")
            )
        })
        || tags().any(|t| matches!(t, [key, value, ..] if key == "archived" && value == "true"))
        || !matches!(
            channel_type_from_group_state_tags(event.tags.iter()),
            Some("stream" | "forum")
        )
    {
        return None;
    }
    Uuid::parse_str(unique("d")?).ok().filter(|id| !id.is_nil())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Tag};

    fn metadata(name: &str, kind: &str, flags: &[&[&str]]) -> (Event, Uuid) {
        let id = Uuid::new_v4();
        let mut tags = vec![
            Tag::identifier(id.to_string()),
            Tag::parse(["name", name]).unwrap(),
            Tag::parse(["t", kind]).unwrap(),
        ];
        tags.extend(
            flags
                .iter()
                .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
        );
        (
            EventBuilder::new(Kind::Custom(KIND_NIP29_GROUP_METADATA as u16), "")
                .tags(tags)
                .sign_with_keys(&Keys::generate())
                .unwrap(),
            id,
        )
    }

    #[test]
    fn channel_name_lookup_requires_one_exact_filter_for_this_relay() {
        let author = Keys::generate().public_key();
        let good = filter("ops", author);
        assert!(!has_marker(&Filter::new().hashtag(MARKER)));
        assert!(has_marker(&good));
        assert_eq!(parse(std::slice::from_ref(&good), author), Some("ops"));
        assert!(parse(&[good.clone(), Filter::new()], author).is_none());
        for bad in [
            filter("ops", Keys::generate().public_key()),
            filter("", author),
            filter("bad\0name", author),
            filter(&"é".repeat(MAX_CHANNEL_NAME_CHARS + 1), author),
            good.clone().identifier(Uuid::new_v4().to_string()),
            good.clone().hashtag("system"),
            good.clone()
                .custom_tag(SingleLetterTag::lowercase(Alphabet::N), "other"),
            good.clone().kind(Kind::TextNote),
            good.clone().limit(0),
            good.search("other"),
        ] {
            assert!(has_marker(&bad));
            assert!(parse(&[bad], author).is_none());
        }
    }

    #[test]
    fn only_active_listed_public_streams_and_forums_match() {
        for kind in ["stream", "forum"] {
            let (event, id) = metadata("Operations", kind, &[&["public"]]);
            assert_eq!(listed_channel_id(&event, "operations"), Some(id));
            assert_eq!(listed_channel_id(&event, "different"), None);
        }
        for (kind, flags) in [
            ("group", vec![&["public"][..]]),
            ("stream", vec![&["private"][..]]),
            ("stream", vec![&["public"][..], &["closed"][..]]),
            ("stream", vec![&["public"][..], &["unlisted"][..]]),
            ("stream", vec![&["public"][..], &["archived", "true"][..]]),
            ("stream", vec![&["public"][..], &["private"][..]]),
            ("stream", vec![&["public"][..], &["name", "other"][..]]),
            ("stream", vec![&["public"][..], &["d", "other"][..]]),
        ] {
            assert_eq!(
                listed_channel_id(&metadata("ops", kind, &flags).0, "ops"),
                None
            );
        }
    }
}
