//! NIP-01 filter matching.
//!
//! Multiple filters are OR-ed; fields within one filter are AND-ed.

use nostr::Filter;

use crate::channel::LEGACY_CHANNEL_TYPES;
use crate::event::StoredEvent;

/// Whether `tag` attributes a workflow message to its owner instead of
/// mentioning them: `["p", <owner>, "", "owner"]` on an event marked
/// `["buzz:workflow", "true"]`. The relay names the owner that way so clients
/// can show who owns the message, and adds a plain `p` tag when the workflow
/// does mention its owner. `#p` matching, the mention index and other mention
/// consumers skip the attribution. The workflow marker keeps the rule off
/// other `p` tags with a fourth field, such as NIP-29 roster roles. An author
/// who marks a tag only withholds a mention they could have left out.
pub fn is_workflow_owner_attribution(event: &nostr::Event, tag: &nostr::Tag) -> bool {
    matches!(tag.as_slice(), [name, _, _, marker, ..] if name == "p" && marker == "owner")
        && event
            .tags
            .iter()
            .any(|tag| tag.as_slice() == ["buzz:workflow", "true"])
}

/// Returns `true` if the event matches any of the provided NIP-01 filters.
pub fn filters_match(filters: &[Filter], event: &StoredEvent) -> bool {
    filters.iter().any(|f| filter_match_one(f, event))
}

/// Result-level read authorization for relay-signed events whose content is
/// private to a single viewer: the kinds in
/// [`crate::kind::RESULT_GATED_KINDS`]. The reader MUST equal the event's
/// `#p` tag (owner). Returns `true` for every other kind.
///
/// This guards every delivery surface — WS historical pull (`req.rs`), HTTP
/// bridge (`bridge.rs`), and live fan-out (`event.rs`) — so a query that
/// bypasses the filter-level `#p` gate (e.g. a kindless `ids:[…]` lookup of
/// a known event id) still cannot read another user's private event.
pub fn reader_authorized_for_event(event: &nostr::Event, reader_pubkey_hex: &str) -> bool {
    let p = nostr::SingleLetterTag::lowercase(nostr::Alphabet::P);
    reader_authorized_for_kind(event.kind.as_u16(), || {
        event
            .tags
            .filter(nostr::TagKind::SingleLetter(p))
            .any(|t| t.content() == Some(reader_pubkey_hex))
    })
}

/// Apply the same visibility gate to a signed event or its stored metadata.
pub fn reader_authorized_for_kind(kind: u16, has_reader_tag: impl FnOnce() -> bool) -> bool {
    !crate::kind::RESULT_GATED_KINDS.contains(&u32::from(kind)) || has_reader_tag()
}

/// The membership notice kinds (44100 added, 44101 removed). Only the relay
/// signs them, and it tags each one with its channel's type:
/// `["t", <channel_type>]` (NIP-CL).
pub const MEMBERSHIP_NOTICE_KINDS: [u32; 2] = [
    crate::kind::KIND_MEMBER_ADDED_NOTIFICATION,
    crate::kind::KIND_MEMBER_REMOVED_NOTIFICATION,
];

/// The tag name that carries a membership notice's channel type.
pub const NOTICE_CHANNEL_TYPE_TAG: &str = "t";

/// Whether `event` is a membership notice (kind 44100/44101).
pub fn is_membership_notice(event: &nostr::Event) -> bool {
    MEMBERSHIP_NOTICE_KINDS.contains(&crate::kind::event_kind_u32(event))
}

/// The channel types whose membership notices `filter` may see: its `#t`
/// values, or [`LEGACY_CHANNEL_TYPES`] when it has no `#t`. A notice without
/// a type tag (stored before NIP-CL) counts as every legacy type.
///
/// This is the one rule for notice visibility (NIP-CL). [`filters_match`]
/// applies it, and `EventQuery::notice_channel_types` applies it in SQL.
pub fn notice_channel_types(filter: &Filter) -> Option<Vec<String>> {
    filter
        .generic_tags
        .get(&nostr::SingleLetterTag::lowercase(nostr::Alphabet::T))
        .map(|values| values.iter().map(ToString::to_string).collect())
}

/// Whether a filter whose visible types are `visible` (see
/// [`notice_channel_types`]) may see membership notice `event`.
///
/// A tagged notice matches when one of its types is visible. An untagged
/// notice is a legacy type, so it matches when a legacy type is visible.
pub fn notice_visible(visible: Option<&[String]>, event: &nostr::Event) -> bool {
    let is_visible = |channel_type: &str| match visible {
        Some(types) => types.iter().any(|t| t == channel_type),
        None => LEGACY_CHANNEL_TYPES.contains(&channel_type),
    };
    let mut tagged = false;
    for tag in event.tags.iter() {
        let tag = tag.as_slice();
        if tag.first().map(String::as_str) != Some(NOTICE_CHANNEL_TYPE_TAG) {
            continue;
        }
        tagged = true;
        if tag
            .get(1)
            .is_some_and(|channel_type| is_visible(channel_type))
        {
            return true;
        }
    }
    !tagged && LEGACY_CHANNEL_TYPES.iter().any(|t| is_visible(t))
}

fn filter_match_one(f: &Filter, ev: &StoredEvent) -> bool {
    // A membership notice's `#t` is its channel type, matched by the notice
    // rule above instead of the plain tag match below.
    let notice = is_membership_notice(&ev.event);
    if notice && !notice_visible(notice_channel_types(f).as_deref(), &ev.event) {
        return false;
    }

    if let Some(kinds) = &f.kinds {
        if !kinds.contains(&ev.event.kind) {
            return false;
        }
    }

    if let Some(authors) = &f.authors {
        if !authors.contains(&ev.event.pubkey) {
            return false;
        }
    }

    if let Some(since) = f.since {
        if ev.event.created_at < since {
            return false;
        }
    }

    if let Some(until) = f.until {
        if ev.event.created_at > until {
            return false;
        }
    }

    // NIP-01 allows prefix matching on event IDs.
    if let Some(ids) = &f.ids {
        let event_id_hex = ev.event.id.to_hex();
        if !ids.iter().any(|id| event_id_hex.starts_with(&id.to_hex())) {
            return false;
        }
    }

    for (tag_key, tag_values) in f.generic_tags.iter() {
        let tag_key_str = tag_key.as_str();
        if notice && tag_key_str == NOTICE_CHANNEL_TYPE_TAG {
            continue;
        }
        // An empty value set matches nothing, so skip the tag walk.
        if tag_values.is_empty() {
            return false;
        }
        // Walk the event's few tags once and look each value up in the
        // filter's set: a live subscription can name thousands of channels.
        // Compare the raw tag name: `tag_key` is a single letter, which
        // `Tag::kind()` round-trips unchanged, and formatting it per tag
        // costs more than the lookup.
        let has_match = ev
            .event
            .tags
            .iter()
            .filter(|t| {
                t.as_slice().first().map(String::as_str) == Some(tag_key_str)
                    && !is_workflow_owner_attribution(&ev.event, t)
            })
            .filter_map(|t| t.content())
            .any(|event_val| tag_values.contains(event_val))
            || (tag_key_str == "p"
                && ev
                    .derived_recipients
                    .iter()
                    .any(|recipient| tag_values.contains(recipient)));
        // Fallback for #h (channel) filters: some events (reactions kind:7,
        // deletions kind:5) derive their channel from the target event and
        // don't carry an h-tag themselves. Use StoredEvent.channel_id as a
        // fallback ONLY when the event has no h-tags at all — if the event
        // has explicit h-tags, those are authoritative and must match.
        if !has_match && tag_key_str == "h" {
            let event_has_h_tags = ev
                .event
                .tags
                .iter()
                .any(|t| t.as_slice().first().map(String::as_str) == Some("h"));
            if !event_has_h_tags {
                if let Some(ch_id) = ev.channel_id {
                    let ch_str = ch_id.to_string();
                    if !tag_values.contains(&ch_str) {
                        return false;
                    }
                } else {
                    return false;
                }
            } else {
                // Event has h-tags but none matched — strict rejection.
                return false;
            }
        } else if !has_match {
            return false;
        }
    }

    true
}

/// Resolves a requested result limit: `default` when absent, otherwise the
/// request saturated to `max`. `Some(0)` stays `0` (NIP-01 "no results").
///
/// Saturates before narrowing, so a huge `usize` limit cannot wrap to `0`
/// through `as u32` or turn negative through `as i64`.
pub fn clamp_limit(limit: Option<usize>, default: u32, max: u32) -> u32 {
    limit.map_or(default, |l| u32::try_from(l).unwrap_or(u32::MAX).min(max))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{make_event_with_keys, make_stored_event};
    use chrono::Utc;
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};

    #[test]
    fn clamp_limit_table() {
        let cases: &[(Option<usize>, u32, u32, u32)] = &[
            (None, 20, 100, 20),
            (Some(0), 20, 100, 0),
            (Some(7), 20, 100, 7),
            (Some(100), 20, 100, 100),
            (Some(101), 20, 100, 100),
            (Some(u32::MAX as usize), 20, 100, 100),
            (Some(u32::MAX as usize + 1), 20, 100, 100),
            (Some(usize::MAX), 20, 100, 100),
            (Some(usize::MAX), 1000, u32::MAX, u32::MAX),
        ];
        for &(limit, default, max, want) in cases {
            assert_eq!(clamp_limit(limit, default, max), want, "{limit:?}");
        }
    }

    fn stored_with_tag(tag: Tag) -> StoredEvent {
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::TextNote, "test")
            .tags([tag])
            .sign_with_keys(&keys)
            .expect("sign");
        StoredEvent::with_received_at(event, Utc::now(), None, true)
    }

    #[test]
    fn a_workflow_owner_attribution_does_not_match_p_filters() {
        let owner = Keys::generate().public_key().to_hex();
        let by_p: Filter = serde_json::from_value(serde_json::json!({"#p": [owner]})).unwrap();
        let attribution: &[&str] = &["p", &owner, "", "owner"];
        let workflow: &[&str] = &["buzz:workflow", "true"];
        let mention: &[&str] = &["p", &owner];
        // (tags, matches `#p: [owner]`)
        let cases: [(&[&[&str]], bool); 4] = [
            (&[attribution, workflow], false),
            (&[attribution, workflow, mention], true),
            // Without the workflow marker the fourth field is something
            // else, such as a NIP-29 roster role, and the tag still matches.
            (&[attribution], true),
            (&[mention], true),
        ];
        for (tags, matches) in cases {
            let event = EventBuilder::new(Kind::Custom(9), "run")
                .tags(
                    tags.iter()
                        .map(|tag| Tag::parse(tag.iter().copied()).unwrap()),
                )
                .sign_with_keys(&Keys::generate())
                .expect("sign");
            let stored = StoredEvent::with_received_at(event, Utc::now(), None, true);
            assert_eq!(
                filters_match(std::slice::from_ref(&by_p), &stored),
                matches,
                "{tags:?}"
            );
        }
    }

    #[test]
    fn a_notice_matches_only_filters_that_know_its_channel_type() {
        let relay = Keys::generate();
        let member = Keys::generate().public_key();
        let notice = |kind: u32, channel_type: Option<&str>| {
            let mut tags = vec![
                Tag::parse(["p", &member.to_hex()]).unwrap(),
                Tag::parse(["h", "c"]).unwrap(),
            ];
            if let Some(channel_type) = channel_type {
                tags.push(Tag::parse([NOTICE_CHANNEL_TYPE_TAG, channel_type]).unwrap());
            }
            let event = EventBuilder::new(Kind::Custom(kind as u16), "")
                .tags(tags)
                .sign_with_keys(&relay)
                .expect("sign");
            StoredEvent::with_received_at(event, Utc::now(), None, true)
        };
        let filter = |json: serde_json::Value| -> Filter { serde_json::from_value(json).unwrap() };
        let p = member.to_hex();
        let all = ["stream", "forum", "dm", "workflow", "system"];
        // (filter, sees untagged, stream, system, a type added later)
        let cases = [
            (
                serde_json::json!({"kinds": [44100, 44101], "#p": [p]}),
                [true, true, false, false],
            ),
            (serde_json::json!({"#p": [p]}), [true, true, false, false]),
            (serde_json::json!({}), [true, true, false, false]),
            (
                serde_json::json!({"#t": ["other"]}),
                [false, false, false, false],
            ),
            (
                serde_json::json!({"kinds": [44100, 44101], "#p": [p], "#t": all}),
                [true, true, true, false],
            ),
            (
                serde_json::json!({"#t": ["system"]}),
                [false, false, true, false],
            ),
            (
                serde_json::json!({"#t": ["dm"]}),
                [true, false, false, false],
            ),
            (
                serde_json::json!({"#t": ["future"]}),
                [false, false, false, true],
            ),
        ];
        for kind in MEMBERSHIP_NOTICE_KINDS {
            let notices = [
                notice(kind, None),
                notice(kind, Some("stream")),
                notice(kind, Some("system")),
                notice(kind, Some("future")),
            ];
            for (json, expected) in &cases {
                let f = filter(json.clone());
                for (ev, expected) in notices.iter().zip(expected) {
                    assert_eq!(
                        filters_match(std::slice::from_ref(&f), ev),
                        *expected,
                        "kind {kind}, filter {json}, notice {:?}",
                        ev.event.tags
                    );
                }
            }
        }
        // Other kinds keep the plain `#t` match.
        let other = notice(44200, Some("system"));
        assert!(filters_match(&[filter(serde_json::json!({}))], &other));
        assert!(filters_match(
            &[filter(serde_json::json!({"#t": ["system"]}))],
            &other
        ));
        assert!(!filters_match(
            &[filter(serde_json::json!({"#t": ["stream"]}))],
            &other
        ));
    }

    #[test]
    fn kind_author_since_until_tag_matching() {
        let keys = Keys::generate();
        let ev = StoredEvent::with_received_at(
            make_event_with_keys(&keys, Kind::TextNote),
            Utc::now(),
            None,
            true,
        );
        let pubkey = keys.public_key();
        let now_ts = nostr::Timestamp::now();
        let past = Timestamp::from(now_ts.as_secs() - 3600);
        let future = Timestamp::from(now_ts.as_secs() + 3600);

        assert!(filters_match(&[Filter::new().kind(Kind::TextNote)], &ev));
        assert!(!filters_match(
            &[Filter::new().kind(Kind::ContactList)],
            &ev
        ));

        assert!(filters_match(&[Filter::new().author(pubkey)], &ev));
        assert!(!filters_match(
            &[Filter::new().author(Keys::generate().public_key())],
            &ev
        ));

        assert!(filters_match(
            &[Filter::new().kind(Kind::TextNote).author(pubkey)],
            &ev
        ));
        assert!(!filters_match(
            &[Filter::new().kind(Kind::ContactList).author(pubkey)],
            &ev
        ));

        assert!(filters_match(&[Filter::new().since(past)], &ev));
        assert!(!filters_match(&[Filter::new().since(future)], &ev));
        assert!(filters_match(&[Filter::new().until(future)], &ev));
        assert!(!filters_match(&[Filter::new().until(past)], &ev));
    }

    #[test]
    fn or_semantics() {
        let ev = make_stored_event(Kind::TextNote, None);
        let miss = Filter::new().kind(Kind::ContactList);
        let hit = Filter::new().kind(Kind::TextNote);
        assert!(filters_match(&[miss.clone(), hit], &ev));
        assert!(!filters_match(
            &[miss, Filter::new().kind(Kind::EventDeletion)],
            &ev
        ));
        assert!(!filters_match(&[], &ev));
    }

    #[test]
    fn tag_matching() {
        let target_id = nostr::EventId::all_zeros();
        let ev = stored_with_tag(Tag::event(target_id));
        assert!(filters_match(&[Filter::new().event(target_id)], &ev));
        assert!(!filters_match(
            &[Filter::new().event(nostr::EventId::from_byte_array([1u8; 32]))],
            &ev
        ));
    }

    #[test]
    fn h_tag_multi_value_filter_matches_any_channel() {
        let channel_a = uuid::Uuid::new_v4();
        let channel_b = uuid::Uuid::new_v4();
        let stored = stored_with_tag(Tag::parse(["h", &channel_b.to_string()]).unwrap());
        let filter = Filter::new().custom_tags(
            nostr::SingleLetterTag::lowercase(nostr::Alphabet::H),
            [channel_a.to_string(), channel_b.to_string()],
        );

        assert!(filters_match(&[filter], &stored));
    }

    #[test]
    fn h_tag_filter_at_the_channel_cap_matches_only_its_channels() {
        let channel = |n: u128| uuid::Uuid::from_u128(n).to_string();
        let filter = Filter::new().custom_tags(
            nostr::SingleLetterTag::lowercase(nostr::Alphabet::H),
            (1..=2048).map(channel),
        );
        let matches = |n| {
            filters_match(
                std::slice::from_ref(&filter),
                &stored_with_tag(Tag::parse(["h", &channel(n)]).unwrap()),
            )
        };

        assert!(matches(1));
        assert!(matches(1024));
        assert!(matches(2048));
        assert!(!matches(4096));
    }

    #[test]
    fn empty_h_tag_filter_matches_nothing() {
        let channel_id = uuid::Uuid::new_v4();
        let stored = stored_with_tag(Tag::parse(["h", &channel_id.to_string()]).unwrap());
        let filter: Filter = serde_json::from_value(serde_json::json!({ "#h": [] })).unwrap();

        assert!(!filters_match(&[filter], &stored));
    }

    #[test]
    fn h_tag_fallback_uses_stored_channel_id() {
        // Reactions (kind:7) and deletions (kind:5) don't carry h-tags —
        // they derive their channel from the target event. The filter
        // should fall back to StoredEvent.channel_id for #h matching.
        let channel_id = uuid::Uuid::new_v4();
        let keys = Keys::generate();

        // Event with NO h-tag but with a stored channel_id.
        let reaction = EventBuilder::new(Kind::Reaction, "👍")
            .tags([Tag::event(nostr::EventId::all_zeros())])
            .sign_with_keys(&keys)
            .expect("sign");
        let stored = StoredEvent::with_received_at(reaction, Utc::now(), Some(channel_id), true);

        let h_filter = Filter::new().kind(Kind::Reaction).custom_tags(
            nostr::SingleLetterTag::lowercase(nostr::Alphabet::H),
            [channel_id.to_string()],
        );

        // Should match via channel_id fallback.
        assert!(filters_match(std::slice::from_ref(&h_filter), &stored));

        // Wrong channel should NOT match.
        let wrong_channel = Filter::new().kind(Kind::Reaction).custom_tags(
            nostr::SingleLetterTag::lowercase(nostr::Alphabet::H),
            [uuid::Uuid::new_v4().to_string()],
        );
        assert!(!filters_match(&[wrong_channel], &stored));

        // No stored channel_id should NOT match.
        let no_channel =
            StoredEvent::with_received_at(stored.event.clone(), Utc::now(), None, true);
        assert!(!filters_match(std::slice::from_ref(&h_filter), &no_channel));

        // Event WITH an explicit h-tag: tag is authoritative, channel_id fallback
        // must NOT override it. Prevents cross-channel leakage.
        let other_channel = uuid::Uuid::new_v4();
        let msg_with_h = EventBuilder::new(Kind::Custom(9), "hello")
            .tags([Tag::parse(["h", &other_channel.to_string()]).unwrap()])
            .sign_with_keys(&keys)
            .expect("sign");
        // channel_id matches the filter, but the h-tag points elsewhere.
        let stored_with_h =
            StoredEvent::with_received_at(msg_with_h, Utc::now(), Some(channel_id), true);
        assert!(
            !filters_match(std::slice::from_ref(&h_filter), &stored_with_h),
            "explicit h-tag must be authoritative — channel_id fallback must not override it"
        );
    }

    #[test]
    fn p_filter_matches_derived_recipients_and_literal_tags() {
        let recipient = Keys::generate().public_key().to_hex();
        let other = Keys::generate().public_key().to_hex();
        let channel_id = uuid::Uuid::new_v4();
        let by_p = |pubkey: &str| -> Filter {
            serde_json::from_value(serde_json::json!({"kinds": [7], "#p": [pubkey]})).unwrap()
        };
        let by_h: Filter = serde_json::from_value(
            serde_json::json!({"kinds": [7], "#h": [channel_id.to_string()]}),
        )
        .unwrap();
        let reaction = |tags: Vec<Tag>, derived: Vec<String>| {
            let event = EventBuilder::new(Kind::Reaction, "+")
                .tags(tags)
                .sign_with_keys(&Keys::generate())
                .expect("sign");
            StoredEvent::with_received_at(event, Utc::now(), Some(channel_id), true)
                .with_derived_recipients(derived)
        };
        let target = Tag::event(nostr::EventId::all_zeros());
        let p_tag = |pubkey: &str| Tag::parse(["p", pubkey]).unwrap();
        // (literal tags, derived recipients, filter, matches)
        let cases: [(Vec<Tag>, Vec<String>, Filter, bool); 7] = [
            (
                vec![target.clone()],
                vec![recipient.clone()],
                by_p(&recipient),
                true,
            ),
            (vec![target.clone()], vec![], by_p(&recipient), false),
            (
                vec![target.clone()],
                vec![other.clone()],
                by_p(&recipient),
                false,
            ),
            (
                vec![target.clone(), p_tag(&recipient)],
                vec![],
                by_p(&recipient),
                true,
            ),
            (
                vec![target.clone(), p_tag(&other)],
                vec![recipient.clone()],
                by_p(&recipient),
                true,
            ),
            (
                vec![target.clone()],
                vec![recipient.clone()],
                by_h.clone(),
                true,
            ),
            (vec![target.clone()], vec![], by_h, true),
        ];
        for (index, (tags, derived, filter, matches)) in cases.into_iter().enumerate() {
            let stored = reaction(tags, derived);
            assert_eq!(filters_match(&[filter], &stored), matches, "case {index}");
        }
    }

    #[test]
    fn reader_authorized_for_event_gates_dm_visibility_by_p() {
        let relay = Keys::generate();
        let owner = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let snapshot = EventBuilder::new(Kind::Custom(crate::kind::KIND_DM_VISIBILITY as u16), "")
            .tags([
                Tag::parse(["d", owner]).unwrap(),
                Tag::parse(["p", owner]).unwrap(),
            ])
            .sign_with_keys(&relay)
            .expect("sign");

        assert!(
            reader_authorized_for_event(&snapshot, owner),
            "owner must be authorized to read their own snapshot"
        );
        assert!(
            !reader_authorized_for_event(&snapshot, other),
            "a third party must NOT be authorized to read another viewer's snapshot"
        );

        // Non-DV events are unaffected by this gate.
        let note = EventBuilder::new(Kind::TextNote, "hi")
            .sign_with_keys(&relay)
            .expect("sign");
        assert!(reader_authorized_for_event(&note, other));
    }

    #[test]
    fn reader_authorized_for_event_gates_agent_turn_metric_by_p() {
        let agent_keys = Keys::generate();
        let owner = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let attacker = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

        // Agent turn metric event: pubkey=agent, p tag=owner (NIP-AM envelope shape).
        let metric = EventBuilder::new(
            Kind::Custom(crate::kind::KIND_AGENT_TURN_METRIC as u16),
            "encrypted-payload",
        )
        .tags([
            Tag::parse(["p", owner]).unwrap(),
            Tag::parse(["agent", &agent_keys.public_key().to_hex()]).unwrap(),
        ])
        .sign_with_keys(&agent_keys)
        .expect("sign");

        assert!(
            reader_authorized_for_event(&metric, owner),
            "owner must be authorized to read their own agent turn metric"
        );
        assert!(
            !reader_authorized_for_event(&metric, attacker),
            "non-owner must NOT be authorized to read an agent turn metric via kindless ids"
        );
        // The authoring agent also does not get read-back (NIP-AM: owner-only read).
        assert!(
            !reader_authorized_for_event(&metric, &agent_keys.public_key().to_hex()),
            "the authoring agent must NOT be authorized to read its own metric event (owner-only)"
        );
    }
}
