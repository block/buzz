//! Representative NIP-50 message search query builder for load testing.
//!
//! Covers two jobs:
//! 1. **Find a message** (10 categories): everyday single/multi-word queries,
//!    channel/author/newest filtered text queries, entity lookups, zero-hit
//!    queries, wide-scope (500–1,000 channel) searches, page-2 pagination, and
//!    WebSocket NIP-50 `REQ`.
//! 2. **Filter-only message queries** (1 regression category): textless
//!    `authors` / `#h` / `since` queries over searchable message kinds.
//!
//! Every Find-a-message query names `kinds ⊆ EDIT_GOVERNED_KINDS` and avoids
//! web-search syntax (`"phrase"`, `-word`, `or`), so it exercises Postgres at
//! `backend=0` and OpenSearch at `backend=2` without being skipped.

use nostr::{Filter, Kind, Timestamp};
use serde_json::{json, Map, Value};

use super::corpus::{
    COMMON_PHRASES, ENTITY_QUERY_TOKENS, HOT_WORDS, MEDIUM_WORDS, ZERO_HIT_TOKENS,
};
use super::scenario::SearchWeights;
use super::stats::Op;

/// Message kinds queried by message search, matching the desktop client and
/// staying a subset of [`buzz_core::media::EDIT_GOVERNED_KINDS`].
pub const SEARCH_KINDS: [u16; 3] = [9, 40002, 40008];

/// Prefix for finite WebSocket NIP-50 search subscription IDs.
pub const SEARCH_SUB_PREFIX: &str = "search-";

/// One representative search workload category.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchCategory {
    SingleWord,
    MultiWord,
    InChannel,
    ByAuthor,
    Newest,
    Entity,
    ZeroHit,
    WideScope,
    Page2,
    WsReq,
    FilterOnly,
}

impl SearchCategory {
    pub fn op(self) -> Op {
        match self {
            SearchCategory::SingleWord => Op::SearchSingleWord,
            SearchCategory::MultiWord => Op::SearchMultiWord,
            SearchCategory::InChannel => Op::SearchInChannel,
            SearchCategory::ByAuthor => Op::SearchByAuthor,
            SearchCategory::Newest => Op::SearchNewest,
            SearchCategory::Entity => Op::SearchEntity,
            SearchCategory::ZeroHit => Op::SearchZeroHit,
            SearchCategory::WideScope => Op::SearchWideScope,
            SearchCategory::Page2 => Op::SearchPage2,
            SearchCategory::WsReq => Op::SearchWsReq,
            SearchCategory::FilterOnly => Op::SearchFilterOnly,
        }
    }
}

/// Inputs available to a simulated client when constructing a search request.
pub struct SearchContext<'a> {
    pub channels: &'a [String],
    pub peer_author_hex: &'a str,
    pub now_secs: u64,
    /// Relative lookback window for `since` filters (seconds).
    pub since_window_secs: u64,
}

/// A built search request ready to execute over HTTP `/query` or WS `REQ`.
#[derive(Clone, Debug)]
pub enum SearchRequest {
    Http { op: Op, filters: Value },
    WsReq { op: Op, filter: Filter },
}

/// Sample a [`SearchCategory`] from `weights` given a uniform draw `u` in
/// `[0, 1)`. Clients with fewer than `wide_scope_min_channels` channels exclude
/// [`SearchCategory::WideScope`], and desktop clients whose WS read loop is
/// managed separately exclude [`SearchCategory::WsReq`]; excluded weights are
/// redistributed across the remaining categories.
pub fn pick_category(
    weights: &SearchWeights,
    is_wide_scope: bool,
    allow_ws_req: bool,
    u: f64,
) -> Option<SearchCategory> {
    let entries = [
        (SearchCategory::SingleWord, weights.single_word),
        (SearchCategory::MultiWord, weights.multi_word),
        (SearchCategory::InChannel, weights.in_channel),
        (SearchCategory::ByAuthor, weights.by_author),
        (SearchCategory::Newest, weights.newest),
        (SearchCategory::Entity, weights.entity),
        (SearchCategory::ZeroHit, weights.zero_hit),
        (
            SearchCategory::WideScope,
            if is_wide_scope {
                weights.wide_scope
            } else {
                0.0
            },
        ),
        (SearchCategory::Page2, weights.page2),
        (
            SearchCategory::WsReq,
            if allow_ws_req { weights.ws_req } else { 0.0 },
        ),
        (SearchCategory::FilterOnly, weights.filter_only),
    ];

    let total: f64 = entries.iter().map(|(_, w)| *w).sum();
    if total <= 0.0 {
        return None;
    }
    let mut target = (u.clamp(0.0, 1.0 - f64::EPSILON)) * total;
    for (cat, weight) in entries {
        if weight <= 0.0 {
            continue;
        }
        if target < weight {
            return Some(cat);
        }
        target -= weight;
    }
    entries
        .iter()
        .rev()
        .find(|(_, w)| *w > 0.0)
        .map(|(cat, _)| *cat)
}

/// Construct a concrete HTTP `/query` or WS `REQ` request for `category`.
pub fn build_request(
    category: SearchCategory,
    ctx: &SearchContext<'_>,
    draw: &mut impl FnMut(usize) -> usize,
) -> SearchRequest {
    let op = category.op();
    if category == SearchCategory::WsReq {
        let query = pick_multi_word(draw);
        let filter = Filter::new()
            .kind(Kind::Custom(SEARCH_KINDS[0]))
            .search(query)
            .limit(30);
        return SearchRequest::WsReq { op, filter };
    }

    let mut obj = Map::new();
    obj.insert("kinds".into(), json!(SEARCH_KINDS));

    match category {
        SearchCategory::SingleWord => {
            obj.insert("search".into(), json!(pick_single_word(draw)));
            obj.insert("search_mode".into(), json!(pick_mode(draw)));
            obj.insert("limit".into(), json!(60));
        }
        SearchCategory::MultiWord => {
            obj.insert("search".into(), json!(pick_multi_word(draw)));
            obj.insert("search_mode".into(), json!(pick_mode(draw)));
            obj.insert("limit".into(), json!(60));
        }
        SearchCategory::InChannel => {
            obj.insert("search".into(), json!(pick_single_word(draw)));
            obj.insert("search_mode".into(), json!(pick_mode(draw)));
            if !ctx.channels.is_empty() {
                let ch = &ctx.channels[draw(ctx.channels.len())];
                obj.insert("#h".into(), json!([ch]));
            }
            if draw(2) == 0 {
                obj.insert(
                    "since".into(),
                    json!(ctx.now_secs.saturating_sub(ctx.since_window_secs)),
                );
            }
            obj.insert("limit".into(), json!(60));
        }
        SearchCategory::ByAuthor => {
            obj.insert("search".into(), json!(pick_single_word(draw)));
            obj.insert("search_mode".into(), json!(pick_mode(draw)));
            if draw(2) == 0 {
                obj.insert("authors".into(), json!([ctx.peer_author_hex]));
            } else {
                obj.insert("search_from".into(), json!("people"));
            }
            obj.insert("limit".into(), json!(60));
        }
        SearchCategory::Newest => {
            obj.insert("search".into(), json!(pick_single_word(draw)));
            obj.insert("search_mode".into(), json!("fulltext"));
            obj.insert("search_sort".into(), json!("newest"));
            if draw(2) == 0 && !ctx.channels.is_empty() {
                let ch = &ctx.channels[draw(ctx.channels.len())];
                obj.insert("#h".into(), json!([ch]));
            }
            if draw(2) == 0 {
                obj.insert(
                    "since".into(),
                    json!(ctx.now_secs.saturating_sub(ctx.since_window_secs)),
                );
            }
            obj.insert("limit".into(), json!(20));
        }
        SearchCategory::Entity => {
            let tok = ENTITY_QUERY_TOKENS[draw(ENTITY_QUERY_TOKENS.len())];
            obj.insert("search".into(), json!(tok));
            obj.insert("search_mode".into(), json!("fulltext"));
            obj.insert("limit".into(), json!(30));
        }
        SearchCategory::ZeroHit => {
            let tok = ZERO_HIT_TOKENS[draw(ZERO_HIT_TOKENS.len())];
            obj.insert("search".into(), json!(tok));
            obj.insert("search_mode".into(), json!("fulltext"));
            obj.insert("limit".into(), json!(20));
        }
        SearchCategory::WideScope => {
            let query = if draw(2) == 0 {
                pick_single_word(draw).to_string()
            } else {
                pick_multi_word(draw)
            };
            // Intentionally no `#h` so the relay evaluates the user's full
            // accessible channel list (e.g. 500–1,000 channels/DMs).
            obj.insert("search".into(), json!(query));
            obj.insert("search_mode".into(), json!(pick_mode(draw)));
            obj.insert("limit".into(), json!(60));
        }
        SearchCategory::Page2 => {
            let hot = HOT_WORDS[draw(HOT_WORDS.len())];
            obj.insert("search".into(), json!(hot));
            obj.insert("search_mode".into(), json!("fulltext"));
            obj.insert("page".into(), json!(2));
            obj.insert("limit".into(), json!(20));
        }
        SearchCategory::FilterOnly => {
            // Textless filter query: exercises the Postgres index path without
            // routing to OpenSearch.
            if !ctx.channels.is_empty() {
                let ch = &ctx.channels[draw(ctx.channels.len())];
                obj.insert("#h".into(), json!([ch]));
            }
            if draw(2) == 0 {
                obj.insert("authors".into(), json!([ctx.peer_author_hex]));
            }
            obj.insert(
                "since".into(),
                json!(ctx.now_secs.saturating_sub(ctx.since_window_secs)),
            );
            obj.insert("limit".into(), json!(20));
        }
        SearchCategory::WsReq => unreachable!("handled above"),
    }

    SearchRequest::Http {
        op,
        filters: Value::Array(vec![Value::Object(obj)]),
    }
}

/// Current Unix seconds for building relative `since` filters.
pub fn now_secs() -> u64 {
    Timestamp::now().as_secs()
}

fn pick_mode(draw: &mut impl FnMut(usize) -> usize) -> &'static str {
    if draw(2) == 0 {
        "prefix"
    } else {
        "fulltext"
    }
}

fn pick_single_word(draw: &mut impl FnMut(usize) -> usize) -> &'static str {
    if draw(2) == 0 {
        HOT_WORDS[draw(HOT_WORDS.len())]
    } else {
        MEDIUM_WORDS[draw(MEDIUM_WORDS.len())]
    }
}

fn pick_multi_word(draw: &mut impl FnMut(usize) -> usize) -> String {
    if draw(3) == 0 {
        return COMMON_PHRASES[draw(COMMON_PHRASES.len())].to_string();
    }
    let a = HOT_WORDS[draw(HOT_WORDS.len())];
    let b = MEDIUM_WORDS[draw(MEDIUM_WORDS.len())];
    if draw(3) == 0 {
        let c = MEDIUM_WORDS[draw(MEDIUM_WORDS.len())];
        format!("{a} {b} {c}")
    } else {
        format!("{a} {b}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_core::media::EDIT_GOVERNED_KINDS;

    #[test]
    fn search_kinds_are_subset_of_searchable_kinds() {
        for k in SEARCH_KINDS {
            assert!(
                EDIT_GOVERNED_KINDS.contains(&k),
                "kind {k} is not in EDIT_GOVERNED_KINDS and would skip OpenSearch"
            );
        }
    }

    #[test]
    fn pick_category_gates_wide_scope_to_wide_clients() {
        let weights = SearchWeights::default();
        let mut saw_wide_for_regular = false;
        let mut saw_wide_for_power = false;
        for i in 0..1_000 {
            let u = (i as f64) / 1_000.0;
            if pick_category(&weights, false, true, u) == Some(SearchCategory::WideScope) {
                saw_wide_for_regular = true;
            }
            if pick_category(&weights, true, true, u) == Some(SearchCategory::WideScope) {
                saw_wide_for_power = true;
            }
            assert_ne!(
                pick_category(&weights, true, false, u),
                Some(SearchCategory::WsReq)
            );
        }
        assert!(!saw_wide_for_regular);
        assert!(saw_wide_for_power);

        let only_wide = SearchWeights {
            single_word: 0.0,
            multi_word: 0.0,
            in_channel: 0.0,
            by_author: 0.0,
            newest: 0.0,
            entity: 0.0,
            zero_hit: 0.0,
            wide_scope: 1.0,
            page2: 0.0,
            ws_req: 0.0,
            filter_only: 0.0,
        };
        assert_eq!(pick_category(&only_wide, false, true, 0.5), None);
        assert_eq!(
            pick_category(&only_wide, true, true, 0.5),
            Some(SearchCategory::WideScope)
        );
    }

    #[test]
    fn generated_filters_match_relay_contract() {
        let channels = vec!["chan-a".to_string(), "chan-b".to_string()];
        let ctx = SearchContext {
            channels: &channels,
            peer_author_hex: "0000000000000000000000000000000000000000000000000000000000000001",
            now_secs: 1_800_000_000,
            since_window_secs: 300,
        };
        let mut step = 0usize;
        let mut draw = |bound: usize| {
            let v = step % bound;
            step += 1;
            v
        };

        let all = [
            SearchCategory::SingleWord,
            SearchCategory::MultiWord,
            SearchCategory::InChannel,
            SearchCategory::ByAuthor,
            SearchCategory::Newest,
            SearchCategory::Entity,
            SearchCategory::ZeroHit,
            SearchCategory::WideScope,
            SearchCategory::Page2,
            SearchCategory::WsReq,
            SearchCategory::FilterOnly,
        ];

        for cat in all {
            match build_request(cat, &ctx, &mut draw) {
                SearchRequest::WsReq { op, filter } => {
                    assert_eq!(op, Op::SearchWsReq);
                    let search = filter.search.expect("ws req carries search text");
                    assert!(!search.is_empty());
                    assert_eq!(filter.limit, Some(30));
                }
                SearchRequest::Http { op, filters } => {
                    assert_eq!(op, cat.op());
                    let arr = filters.as_array().expect("filters array");
                    assert_eq!(arr.len(), 1);
                    let f = arr[0].as_object().expect("filter object");
                    assert_eq!(f.get("kinds"), Some(&json!(SEARCH_KINDS)));
                    if cat == SearchCategory::FilterOnly {
                        assert!(!f.contains_key("search"));
                        assert!(!f.contains_key("search_from"));
                    } else {
                        let q = f.get("search").and_then(Value::as_str).unwrap();
                        assert!(!q.is_empty());
                        assert!(!q.contains('"'), "unexpected phrase syntax in {q}");
                        assert!(!q
                            .split_whitespace()
                            .any(|t| t == "or" || t.starts_with('-')));
                    }
                    if cat == SearchCategory::WideScope {
                        assert!(!f.contains_key("#h"), "wide_scope must omit #h");
                    }
                    if cat == SearchCategory::Page2 {
                        assert_eq!(f.get("page"), Some(&json!(2)));
                    }
                    if cat == SearchCategory::Newest {
                        assert_eq!(f.get("search_sort"), Some(&json!("newest")));
                    }
                }
            }
        }
    }
}
