//! Live mention subscriptions (NIP-11 extension `buzz-live-mentions`).
//!
//! A REQ whose only filter names the mention kinds, a `#p`, no `#h`, and the
//! marker `#t: ["buzz:mentions"]` receives, live, every channel event that
//! p-tags one of its pubkeys, from every channel the reader may read. Without
//! the marker a no-`#h` filter keeps receiving community-global events only.
//!
//! The marker follows the NIP-CL system opt-in (`#t: ["system"]`): a `#t`
//! value in an ordinary Nostr filter, so any client can send it. The relay
//! strips it before the filter is matched, because events do not carry it.
//!
//! The read scope is the one history uses for the same filter: the
//! connection's cached channel access, narrowed by a scoped token's channels.
//! A named-only (system) channel or an unlisted open channel is outside it.
//! Each delivery re-checks that access for its recipient (see
//! `handlers::event::check_fanout_access`).

use nostr::{Alphabet, Filter, SingleLetterTag};

use crate::subscription::{ADDRESSED_KINDS, MAX_ADDRESSED_P_VALUES};

/// The `#t` value that opts a filter in.
pub const MARKER: &str = "buzz:mentions";

/// The NIP-11 `supported_extensions` entry.
pub const EXTENSION: &str = "buzz-live-mentions";

/// Most addressed subscriptions one connection may hold. A client needs one
/// per community; the extra room covers a replacement in flight.
pub const MAX_ADDRESSED_SUBSCRIPTIONS_PER_CONN: usize = 4;

/// Most events one addressed REQ replays. A replay is queued to the client's
/// outbound buffer, which the connection's other backfills share, and a frame
/// that still finds it full after a bounded wait ends the connection. The cap
/// is headroom that keeps the replays of the subscriptions a connection may
/// hold (plus one for a replacement in flight) well inside that buffer, so the
/// wait is rarely needed; it is not an exact fit. The default buffer is 1000
/// frames: 5 x 200.
pub const ADDRESSED_HISTORY_LIMIT: usize = 200;

/// The replay limit for a relay whose outbound buffer holds `send_buffer_size`
/// frames (`BUZZ_SEND_BUFFER`): [`ADDRESSED_HISTORY_LIMIT`], or less if the
/// buffer is configured so small that
/// [`MAX_ADDRESSED_SUBSCRIPTIONS_PER_CONN`] replays and one more would not
/// fit. Never below 1.
pub fn history_limit(send_buffer_size: usize) -> usize {
    ADDRESSED_HISTORY_LIMIT
        .min(send_buffer_size / (MAX_ADDRESSED_SUBSCRIPTIONS_PER_CONN + 1))
        .max(1)
}

/// `filter` with its `limit` clamped to [`history_limit`]: a missing limit or
/// a larger one becomes the cap, as NIP-01 relays clamp, and the client pages
/// back with `until`. `limit: 0` stays 0 (no history).
pub fn clamp_history_limit(mut filter: Filter, send_buffer_size: usize) -> Filter {
    let cap = history_limit(send_buffer_size);
    filter.limit = Some(filter.limit.map_or(cap, |limit| limit.min(cap)));
    filter
}

/// The NIP-11 `live_mentions` descriptor for a relay whose outbound buffer
/// holds `send_buffer_size` frames.
pub fn descriptor(send_buffer_size: usize) -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "marker": { "tag": "t", "value": MARKER },
        "kinds": ADDRESSED_KINDS,
        "max_p_values": MAX_ADDRESSED_P_VALUES,
        "max_subscriptions_per_connection": MAX_ADDRESSED_SUBSCRIPTIONS_PER_CONN,
        "max_history_limit": history_limit(send_buffer_size),
    })
}

/// The CLOSED reason for a REQ that carries the marker while the relay does
/// not serve live mentions.
pub const NOT_ENABLED: &str = "unsupported: live mention subscriptions are not enabled";

/// The CLOSED reason for an addressed REQ past the per-connection limit.
pub const TOO_MANY_SUBSCRIPTIONS: &str =
    "restricted: too many live mention subscriptions on this connection";

/// The CLOSED reason when Redis cannot confirm live delivery before history.
pub const LIVE_UNAVAILABLE: &str = "error: live mention delivery unavailable";

/// The CLOSED reason when the Redis link may have lost mentions.
pub const LINK_LOST: &str = "error: live delivery interrupted; resubscribe";

fn marker_values(filter: &Filter) -> Option<&std::collections::BTreeSet<String>> {
    filter
        .generic_tags
        .get(&SingleLetterTag::lowercase(Alphabet::T))
}

/// Whether `filter` carries the opt-in marker.
pub fn has_marker(filter: &Filter) -> bool {
    marker_values(filter).is_some_and(|values| values.contains(MARKER))
}

/// Whether `event` is published to its community's addressed topic as well as its
/// channel's topic: a mention kind that p-tags someone. One predicate for the
/// publisher and for the registry's addressed index keys.
pub fn is_addressed_event(event: &nostr::Event) -> bool {
    crate::subscription::is_addressed_kind(event.kind)
        && event
            .tags
            .iter()
            .any(|tag| tag.kind().to_string() == "p" && tag.content().is_some())
}

/// Whether any of `filters` carries the opt-in marker.
pub fn any_marker(filters: &[Filter]) -> bool {
    filters.iter().any(has_marker)
}

/// Validate a REQ that carries the marker and return its single filter with
/// the marker removed, ready to match events. `Err` is the CLOSED reason.
///
/// Refuses, rather than quietly narrowing: a REQ that mixes the addressed
/// filter with others; kinds other than [`ADDRESSED_KINDS`]; a `#h`, `ids`,
/// `search`, or no `#p`; and more than [`MAX_ADDRESSED_P_VALUES`] recipients.
pub fn parse_req(filters: &[Filter]) -> Result<Filter, String> {
    let [filter] = filters else {
        return Err(
            "invalid: a buzz:mentions filter must be the only filter in its REQ".to_string(),
        );
    };
    let kinds_ok = filter.kinds.as_ref().is_some_and(|kinds| {
        !kinds.is_empty() && kinds.iter().all(|k| ADDRESSED_KINDS.contains(&k.as_u16()))
    });
    if !kinds_ok {
        return Err(format!(
            "invalid: buzz:mentions requires kinds within {ADDRESSED_KINDS:?}"
        ));
    }
    if filter
        .generic_tags
        .contains_key(&SingleLetterTag::lowercase(Alphabet::H))
    {
        return Err("invalid: buzz:mentions cannot name a channel (#h)".to_string());
    }
    if filter.ids.is_some() || filter.search.is_some() {
        return Err("invalid: buzz:mentions does not take ids or search".to_string());
    }
    let recipients = filter
        .generic_tags
        .get(&SingleLetterTag::lowercase(Alphabet::P))
        .map_or(0, |values| values.len());
    if recipients == 0 {
        return Err("invalid: buzz:mentions requires #p".to_string());
    }
    if recipients > MAX_ADDRESSED_P_VALUES {
        return Err(format!(
            "restricted: buzz:mentions allows at most {MAX_ADDRESSED_P_VALUES} #p values"
        ));
    }

    let mut stripped = filter.clone();
    let t = SingleLetterTag::lowercase(Alphabet::T);
    if let Some(values) = stripped.generic_tags.get_mut(&t) {
        values.remove(MARKER);
        if values.is_empty() {
            stripped.generic_tags.remove(&t);
        }
    }
    Ok(stripped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(json: serde_json::Value) -> Filter {
        serde_json::from_value(json).expect("filter")
    }

    fn p(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{i:064x}")).collect()
    }

    fn opted_in() -> serde_json::Value {
        serde_json::json!({"kinds": [9, 40007], "#p": p(2), "#t": [MARKER]})
    }

    #[test]
    fn a_marked_filter_is_stripped_of_its_marker_and_nothing_else() {
        let parsed = parse_req(&[filter(opted_in())]).expect("accepted");
        assert!(!has_marker(&parsed));
        assert!(!parsed
            .generic_tags
            .contains_key(&SingleLetterTag::lowercase(Alphabet::T)));
        assert_eq!(parsed.kinds.as_ref().map(|k| k.len()), Some(2));
        assert_eq!(
            parsed
                .generic_tags
                .get(&SingleLetterTag::lowercase(Alphabet::P))
                .map(|v| v.len()),
            Some(2)
        );
    }

    #[test]
    fn other_t_values_stay_as_ordinary_constraints() {
        let parsed = parse_req(&[filter(serde_json::json!({
            "kinds": [9], "#p": p(1), "#t": [MARKER, "release"],
        }))])
        .expect("accepted");
        let t = parsed
            .generic_tags
            .get(&SingleLetterTag::lowercase(Alphabet::T))
            .expect("t kept");
        assert!(t.contains("release") && !t.contains(MARKER));
    }

    #[test]
    fn the_marker_is_found_only_on_the_t_tag() {
        assert!(has_marker(&filter(opted_in())));
        assert!(!has_marker(&filter(
            serde_json::json!({"kinds": [9], "#p": p(1)})
        )));
        assert!(!has_marker(&filter(
            serde_json::json!({"kinds": [9], "#t": ["system"]})
        )));
    }

    #[test]
    fn a_marked_filter_beside_any_other_filter_is_refused() {
        let other = filter(serde_json::json!({"kinds": [1]}));
        let err = parse_req(&[filter(opted_in()), other.clone()]).expect_err("mixed");
        assert!(err.contains("only filter"), "{err}");
        let err = parse_req(&[other, filter(opted_in())]).expect_err("mixed");
        assert!(err.contains("only filter"), "{err}");
        let err = parse_req(&[filter(opted_in()), filter(opted_in())]).expect_err("twice");
        assert!(err.contains("only filter"), "{err}");
    }

    #[test]
    fn kinds_must_be_present_and_inside_the_mention_kinds() {
        for bad in [
            serde_json::json!({"#p": p(1), "#t": [MARKER]}),
            serde_json::json!({"kinds": [], "#p": p(1), "#t": [MARKER]}),
            serde_json::json!({"kinds": [9, 1], "#p": p(1), "#t": [MARKER]}),
            serde_json::json!({"kinds": [30622], "#p": p(1), "#t": [MARKER]}),
        ] {
            let err = parse_req(&[filter(bad)]).expect_err("kinds");
            assert!(err.contains("kinds"), "{err}");
        }
    }

    #[test]
    fn channel_ids_search_and_a_missing_p_are_refused() {
        let channel = uuid::Uuid::new_v4().to_string();
        for (bad, needle) in [
            (
                serde_json::json!({"kinds": [9], "#p": p(1), "#h": [channel], "#t": [MARKER]}),
                "#h",
            ),
            (
                serde_json::json!({"kinds": [9], "#p": p(1), "ids": [format!("{:064x}", 1)], "#t": [MARKER]}),
                "ids",
            ),
            (
                serde_json::json!({"kinds": [9], "#p": p(1), "search": "x", "#t": [MARKER]}),
                "search",
            ),
            (
                serde_json::json!({"kinds": [9], "#t": [MARKER]}),
                "requires #p",
            ),
        ] {
            let err = parse_req(&[filter(bad)]).expect_err(needle);
            assert!(err.contains(needle), "{err}");
        }
    }

    #[test]
    fn the_p_bound_is_exact() {
        let at = serde_json::json!({
            "kinds": [9], "#p": p(MAX_ADDRESSED_P_VALUES), "#t": [MARKER],
        });
        assert!(parse_req(&[filter(at)]).is_ok());
        let over = serde_json::json!({
            "kinds": [9], "#p": p(MAX_ADDRESSED_P_VALUES + 1), "#t": [MARKER],
        });
        let err = parse_req(&[filter(over)]).expect_err("over budget");
        assert!(err.starts_with("restricted:"), "{err}");
    }

    #[test]
    fn the_descriptor_states_what_the_relay_enforces() {
        let d = descriptor(1_000);
        assert_eq!(d["max_history_limit"], ADDRESSED_HISTORY_LIMIT);
        assert_eq!(d["marker"]["value"], MARKER);
        assert_eq!(d["kinds"], serde_json::json!([9, 40003, 40007, 46010]));
        assert_eq!(d["max_p_values"], MAX_ADDRESSED_P_VALUES);
    }

    /// A missing limit and a large one both become the cap, a smaller one is
    /// kept, and `limit: 0` still means no history.
    ///
    /// Mutation: skip the clamp (return the filter unchanged) → the missing
    /// and the large limits stay as sent.
    #[test]
    fn the_history_limit_is_clamped_to_the_cap() {
        let with = |limit: Option<usize>| {
            let mut f = filter(opted_in());
            f.limit = limit;
            clamp_history_limit(f, 1_000).limit
        };
        assert_eq!(with(None), Some(ADDRESSED_HISTORY_LIMIT));
        assert_eq!(with(Some(1_000_000)), Some(ADDRESSED_HISTORY_LIMIT));
        assert_eq!(with(Some(50)), Some(50));
        assert_eq!(with(Some(0)), Some(0));
    }

    /// Every addressed subscription a connection may hold, and one more for a
    /// replacement in flight, can replay a full page into the buffer at once,
    /// at the default size and at any size the relay is configured with.
    ///
    /// Mutation: raise `ADDRESSED_HISTORY_LIMIT` to 1000 → the default buffer
    /// no longer holds five pages.
    #[test]
    fn the_cap_leaves_room_for_every_subscription_in_the_buffer() {
        let default_buffer = 1_000;
        assert!(
            (MAX_ADDRESSED_SUBSCRIPTIONS_PER_CONN + 1) * history_limit(default_buffer)
                <= default_buffer
        );
        assert_eq!(history_limit(default_buffer), ADDRESSED_HISTORY_LIMIT);
        for buffer in [0, 1, 4, 5, 10, 99, 250, 999, 10_000] {
            let limit = history_limit(buffer);
            assert!((1..=ADDRESSED_HISTORY_LIMIT).contains(&limit));
            if buffer > MAX_ADDRESSED_SUBSCRIPTIONS_PER_CONN {
                assert!(
                    (MAX_ADDRESSED_SUBSCRIPTIONS_PER_CONN + 1) * limit <= buffer,
                    "{buffer}: {limit}"
                );
            }
        }
    }
}
