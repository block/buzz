//! How the index analyzes message text and how a search ranks it.
//!
//! Every relevance choice lives here: the analyzers, the text fields they
//! fill, the match query and the age rescore. The rest of [`super`] only
//! filters and pages. The reasons the code can't show:
//!
//! - **Letters and digits stay together.** `word_delimiter_graph` splits at
//!   `.`, `_`, `-`, `:` and case changes but not between letters and digits,
//!   so a hex id stays one token instead of dozens of fragments. The query
//!   is split the same way, so part of an identifier (`snake_case` of
//!   `snake_case_name`, `OutboxBatch` of `SearchOutboxBatch`) finds it. On
//!   `content` the split parts are a phrase, so `foo_bar` ranks itself, then
//!   `foo bar`. The stem field keeps no positions, so there the parts match
//!   anywhere: a message holding `foo` and `bar` apart is still found, last.
//! - **No inline typos; optional last word only in `Prefix` relevance.**
//!   Every word matches exactly or by stem — no fuzzy/typo clauses. In a
//!   multi-word [`SearchMode::Prefix`] relevance query, every completed word
//!   is required while the last word is optional (boosting hits that match it
//!   without dropping results during a mid-word typing pause).
//!   [`SearchMode::FullText`] and newest order require every word, including
//!   the last.
//! - **No prefix index.** `SearchMode::Prefix` runs the same whole-word and
//!   stem query as `SearchMode::FullText`, differing only in keeping the
//!   trailing word optional in multi-word relevance searches. An `edge_ngram`
//!   prefix subfield roughly doubled the index size and cut bulk indexing
//!   speed to a quarter, while stemming and identifier splitting already cover
//!   most of what Postgres's `'simple'` prefix search did.
//! - **Web-search syntax stays on Postgres.** A full-text query with a
//!   `"phrase"`, a `-word` or `or` is routed there (see `crate::backend`):
//!   this query reads each of them as a word to match.
//! - **Phrase and proximity are a rescore.** They read the positions of
//!   every message holding all the words. In the main query that cost 55 ms
//!   for two common words on a million messages, against 22 ms over the top
//!   [`RESCORE_WINDOW`] hits, and it grows with the history.
//! - **Age is a rescore too**: `0.5 + 0.5 × 0.5^(age / 30 days)`, applied to
//!   the top [`RESCORE_WINDOW`] hits per shard unless the query has a date
//!   filter (`since` or `until`), in which case the age rescore is skipped so
//!   older matches inside the requested window are not penalized. Single-word
//!   date-filtered queries omit `rescore` and tie-break equal scores by
//!   `created_at desc, event_id asc`; multi-word date-filtered queries keep
//!   the phrase rescore and therefore have no timestamp tiebreaker. Matching
//!   can still skip documents that cannot reach the top, so cost does not grow
//!   with every match of a common word. The trade-off: recency cannot lift a
//!   weak match from outside the window.
//! - **Serverless.** Built-in analysis only (no ICU plugin), and no scripts
//!   are used. `word_delimiter_graph`, the `light_english` stemmer and
//!   `rescore` with a `function_score` decay were checked on a NextGen
//!   Serverless collection, where an inline Painless `script_score` also
//!   ran.

use crate::SearchMode;
use serde_json::{json, Value};

/// Query words past this many are ignored.
const MAX_WORDS: usize = 32;
/// The analyzers split a word into parts (`foo_bar`, `fooBar`, `a.b.c`), and
/// each part is a clause of its own. The query keeps its words up to this
/// many parts and cuts the rest, so a pasted line cannot pass OpenSearch's
/// limit of 1,024 clauses: a part costs at most an exact and a stem clause,
/// plus one more for a split word's original form.
const MAX_PARTS: usize = 64;
/// Weight of a word matched only through its stem.
const STEM_WEIGHT: f64 = 0.4;
/// Bonus weight of the query found as an exact phrase. An exact phrase is
/// also within [`PROXIMITY_SLOP`], so it earns both bonuses.
const PHRASE_WEIGHT: f64 = 2.0;
/// Bonus weight of the query words found within [`PROXIMITY_SLOP`] moves of
/// each other.
const PROXIMITY_WEIGHT: f64 = 1.0;
const PROXIMITY_SLOP: u32 = 4;

/// How many of the best hits by Q the age factor reorders, and so how far
/// relevance results go: past the window a hit would keep Q alone and
/// interleave with the window's, so pages would repeat or skip hits. It
/// covers the relay's search scan, which pages through up to
/// [`buzz_db::DEFAULT_MAX_PAGE_LIMIT`] candidates. On a million messages,
/// 1,000 rather than 500 added 3 ms to a one-word search (29 to 32 ms) and
/// nothing measurable to longer ones, whose matching costs far more.
pub(super) const RESCORE_WINDOW: i64 = 1_000;
const _: () = assert!(RESCORE_WINDOW >= buzz_db::DEFAULT_MAX_PAGE_LIMIT);
/// T never falls below this, so old exact matches survive.
const AGE_FLOOR: f64 = 0.5;
/// Age at which the decaying part of T has halved.
const AGE_HALF_LIFE_DAYS: u32 = 30;

/// The index's `analysis` settings.
pub(super) fn analysis() -> Value {
    json!({
        "filter": {
            "word_parts": {
                "type": "word_delimiter_graph",
                "preserve_original": true,
                "split_on_numerics": false
            },
            "light_stem": { "type": "stemmer", "language": "light_english" }
        },
        "analyzer": {
            "message": analyzer(&["word_parts", "lowercase", "asciifolding"]),
            "message_stem": analyzer(&["word_parts", "lowercase", "asciifolding", "light_stem"])
        }
    })
}

fn analyzer(filters: &[&str]) -> Value {
    json!({ "type": "custom", "tokenizer": "standard", "filter": filters })
}

/// The mapping of `content`, the message text.
pub(super) fn content_mapping() -> Value {
    json!({
        "type": "text",
        "analyzer": "message",
        "fields": {
            "stem": {
                "type": "text",
                "analyzer": "message_stem",
                "index_options": "freqs"
            }
        }
    })
}

/// A search's text: what matches, and the phrase bonus for a
/// [`rescore`].
pub(super) struct TextQuery {
    /// The words: which messages match, and their Q before any bonus.
    pub(super) matched: Value,
    /// The phrase and proximity bonus, for queries of two words or more.
    bonus: Option<Value>,
}

/// The text query for `text`, or `None` if it has no words.
/// `ranked` says whether hits are ordered by score; only in a multi-word
/// [`SearchMode::Prefix`] relevance query is the trailing word optional,
/// while [`SearchMode::FullText`] and unranked queries require every word.
pub(super) fn text_query(text: &str, mode: SearchMode, ranked: bool) -> Option<TextQuery> {
    let words = query_words(text);
    let (last, completed) = words.split_last()?;
    let mut must: Vec<Value> = completed.iter().map(|word| word_clause(word)).collect();
    let mut should = Vec::new();
    if ranked && mode == SearchMode::Prefix && !completed.is_empty() {
        should.push(word_clause(last));
    } else {
        must.push(word_clause(last));
    }
    let matched = json!({ "bool": {
        "must": must,
        "should": should
    } });
    if words.len() < 2 {
        return Some(TextQuery {
            matched,
            bonus: None,
        });
    }
    let phrase = words.join(" ");
    let bonus = |slop: u32, boost: f64| json!({ "match_phrase": { "content": { "query": phrase, "slop": slop, "boost": boost } } });
    Some(TextQuery {
        matched,
        bonus: Some(json!({ "bool": {
            "should": [bonus(0, PHRASE_WEIGHT), bonus(PROXIMITY_SLOP, PROXIMITY_WEIGHT)]
        } })),
    })
}

/// The words of `text` (up to [`MAX_WORDS`], cut at [`MAX_PARTS`] parts).
fn query_words(text: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut parts = 0;
    // A punctuation-only word analyzes to nothing and would count against
    // the minimum without ever matching.
    for word in text
        .split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .take(MAX_WORDS)
    {
        let mut cut = None;
        let mut chars = word.char_indices().peekable();
        let mut previous = None;
        while let Some((at, char)) = chars.next() {
            if starts_part(previous, char, chars.peek().map(|&(_, next)| next)) {
                if parts == MAX_PARTS {
                    cut = Some(at);
                    break;
                }
                parts += 1;
            }
            previous = Some(char);
        }
        let kept = &word[..cut.unwrap_or(word.len())];
        if kept.chars().any(char::is_alphanumeric) {
            words.push(kept);
        }
        if cut.is_some() {
            break;
        }
    }
    words
}

/// Whether `char` starts a new part of a word, as the analyzers split it:
/// after punctuation, at a case change (`fooBar`, the `S` of `HTTPServer`),
/// and at each ideograph or kana, which the tokenizer keeps apart. It may
/// count more parts than the analyzers make, never fewer.
fn starts_part(previous: Option<char>, char: char, next: Option<char>) -> bool {
    if !char.is_alphanumeric() {
        return false;
    }
    let Some(previous) = previous.filter(|previous| previous.is_alphanumeric()) else {
        return true;
    };
    is_ideograph_or_kana(char)
        || is_ideograph_or_kana(previous)
        || char.is_uppercase()
            && (previous.is_lowercase()
                || previous.is_uppercase() && next.is_some_and(char::is_lowercase))
}

fn is_ideograph_or_kana(char: char) -> bool {
    matches!(char,
        '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..)
}

/// One query word, matched exactly or by stem, scored by the best of them.
fn word_clause(word: &str) -> Value {
    json!({ "dis_max": { "queries": [exact_clause(word), stem_clause(word)] } })
}

fn exact_clause(word: &str) -> Value {
    json!({ "match": { "content": { "query": word, "operator": "and" } } })
}

fn stem_clause(word: &str) -> Value {
    json!({ "match": { "content.stem": {
        "query": word, "operator": "and", "boost": STEM_WEIGHT
    } } })
}

/// The rescores of a relevance search over the top [`RESCORE_WINDOW`] hits:
/// add `text`'s phrase bonus to their Q, then (when `age_at` is `Some`)
/// multiply it by the age factor at that Unix timestamp; see [`age_factor`].
/// Returns `None` when neither rescore applies (single-word date-filtered
/// search).
pub(super) fn rescore(text: &TextQuery, age_at: Option<i64>) -> Option<Value> {
    let bonus = text.bonus.as_ref().map(|bonus| {
        json!({
            "window_size": RESCORE_WINDOW,
            "query": {
                "rescore_query": bonus,
                "query_weight": 1.0,
                "rescore_query_weight": 1.0,
                "score_mode": "total"
            }
        })
    });
    let rescores: Vec<Value> = bonus.into_iter().chain(age_at.map(age_rescore)).collect();
    (!rescores.is_empty()).then_some(Value::Array(rescores))
}

fn age_rescore(now: i64) -> Value {
    json!({
        "window_size": RESCORE_WINDOW,
        "query": {
            "rescore_query": { "function_score": {
                "query": { "match_all": {} },
                "functions": [
                    {
                        "exp": { "created_at": {
                            "origin": now.to_string(),
                            "scale": format!("{AGE_HALF_LIFE_DAYS}d"),
                            "decay": 0.5
                        } },
                        "weight": 1.0 - AGE_FLOOR
                    },
                    { "weight": AGE_FLOOR }
                ],
                "score_mode": "sum",
                "boost_mode": "replace"
            } },
            "query_weight": 1.0,
            "rescore_query_weight": 1.0,
            "score_mode": "multiply"
        }
    })
}

/// T for a message created at `created_at`, at `now` (both Unix seconds):
/// what [`rescore`] multiplies by. A message from the future (clock
/// skew) decays as if as old, as the index's decay does.
pub(super) fn age_factor(created_at: i64, now: i64) -> f64 {
    let age_days = now.abs_diff(created_at) as f64 / 86_400.0;
    AGE_FLOOR + (1.0 - AGE_FLOOR) * 0.5_f64.powf(age_days / f64::from(AGE_HALF_LIFE_DAYS))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_factor_halves_its_decaying_part_every_thirty_days() {
        let now = 1_800_000_000;
        let day = 86_400;
        for (age, expected) in [(0, 1.0), (30 * day, 0.75), (60 * day, 0.625)] {
            assert!((age_factor(now - age, now) - expected).abs() < 1e-9);
        }
        assert!((age_factor(now - 3650 * day, now) - AGE_FLOOR).abs() < 1e-9);
    }

    #[test]
    fn punctuation_only_queries_have_no_words() {
        assert!(text_query(" ' : & | ", SearchMode::FullText, true).is_none());
        assert!(text_query("alpha ' bet", SearchMode::FullText, true).is_some());
    }

    #[test]
    fn text_query_requires_all_words_except_ranked_prefix_trailing_word_and_has_no_typos() {
        for (mode, ranked, expected_must, expected_should) in [
            (SearchMode::FullText, true, 2, 0),
            (SearchMode::FullText, false, 2, 0),
            (SearchMode::Prefix, true, 1, 1),
            (SearchMode::Prefix, false, 2, 0),
        ] {
            let tq = text_query("budget review", mode, ranked).expect("words");
            assert_eq!(
                tq.matched["bool"]["must"].as_array().unwrap().len(),
                expected_must,
                "{mode:?} ranked={ranked}"
            );
            assert_eq!(
                tq.matched["bool"]["should"].as_array().unwrap().len(),
                expected_should,
                "{mode:?} ranked={ranked}"
            );
            assert!(
                !tq.matched.to_string().contains("fuzziness"),
                "no inline typo clauses in {mode:?} ranked={ranked}"
            );
        }
    }

    #[test]
    fn rescore_omits_age_when_age_at_is_none() {
        let single = text_query("budget", SearchMode::FullText, true).expect("single");
        let multi = text_query("budget review", SearchMode::FullText, true).expect("multi");
        let now = 1_800_000_000;

        assert_eq!(
            rescore(&single, Some(now))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(rescore(&single, None).is_none());
        assert_eq!(
            rescore(&multi, Some(now))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let multi_no_age = rescore(&multi, None).unwrap();
        assert_eq!(multi_no_age.as_array().unwrap().len(), 1);
        assert!(!multi_no_age.to_string().contains("function_score"));
    }
}
