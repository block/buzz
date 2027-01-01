//! How the evaluation reads message text: words, links, and when two texts
//! are the same.

use std::collections::HashSet;

/// Fewest characters in a candidate word.
const MIN_WORD_CHARS: usize = 3;

/// Most characters in a candidate word. Ties in rarity go to the longer
/// word, so without a cap pasted hashes and keys would fill the queries.
const MAX_WORD_CHARS: usize = 30;

/// English words too common to search for, of at least three characters.
const STOPWORDS: &[&str] = &[
    "about", "after", "again", "all", "also", "and", "any", "are", "back", "because", "been",
    "before", "being", "between", "both", "but", "can", "come", "could", "did", "does", "doing",
    "done", "down", "each", "even", "few", "for", "from", "get", "gets", "getting", "going", "got",
    "had", "has", "have", "having", "her", "here", "hers", "him", "his", "how", "into", "its",
    "just", "know", "let", "like", "made", "make", "many", "may", "might", "more", "most", "much",
    "must", "new", "nor", "not", "now", "off", "one", "only", "other", "our", "ours", "out",
    "over", "own", "really", "same", "see", "she", "should", "some", "still", "such", "sure",
    "take", "than", "that", "the", "their", "theirs", "them", "then", "there", "these", "they",
    "thing", "things", "think", "this", "those", "through", "too", "under", "until", "use", "very",
    "want", "was", "way", "well", "were", "what", "when", "where", "which", "while", "who", "whom",
    "why", "will", "with", "would", "yes", "yet", "you", "your", "yours",
];

/// Lowercase Latin letters with a diacritic and the ASCII that OpenSearch's
/// `asciifolding` filter gives for each. An integration test checks every
/// letter against the index's analyzer.
pub const FOLDED_LETTERS: &[(&str, &str)] = &[
    ("a", "àáâãäåāăąạảấầẩẫậắằẳẵặ"),
    ("c", "çćĉċč"),
    ("d", "ðďđ"),
    ("e", "èéêëēĕėęěẹẻẽếềểễệ"),
    ("g", "ĝğġģ"),
    ("h", "ĥħ"),
    ("i", "ìíîïĩīĭįıỉị"),
    ("j", "ĵ"),
    ("k", "ķ"),
    ("l", "ĺļľŀł"),
    ("n", "ñńņňŉŋ"),
    ("o", "òóôõöøōŏőơọỏốồổỗộớờởỡợ"),
    ("q", "ĸ"),
    ("r", "ŕŗř"),
    ("s", "śŝşšſ"),
    ("t", "ţťŧ"),
    ("u", "ùúûüũūŭůűųưụủứừửữự"),
    ("w", "ŵ"),
    ("y", "ýÿŷỳỵỷỹ"),
    ("z", "źżž"),
    ("ae", "æ"),
    ("ij", "ĳ"),
    ("oe", "œ"),
    ("ss", "ß"),
    ("th", "þ"),
];

/// One run of letters and digits in a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Word {
    /// Which run it is, counting from 0: what a selector records.
    pub position: u32,
    /// The run, lowercased.
    pub text: String,
    /// Whether a query may use it: 3 to 30 characters, standing alone
    /// between spaces apart from punctuation around it, and not a stopword,
    /// a number, a mention, or `or`.
    ///
    /// A word joined to another, as in `search/index.rs` or `a.b.c`, is not
    /// a candidate. Postgres indexes such text as one path or host, so it
    /// could never find the part, and a query built from one would measure
    /// token splitting instead of ranking. Links are joined text too.
    ///
    /// Nor is a word that Postgres can't find because of the characters
    /// around it, as in `/deploy`, `<rollback>`, `-3rd` or `_deploy._`. A test
    /// on Postgres tries pairs of ASCII punctuation characters, and every
    /// other character up to U+FFFF that isn't a letter or digit. Nor is a
    /// word that Postgres splits, as in `7e3fa`: see [`split_by_postgres`].
    pub candidate: bool,
}

/// Punctuation outside ASCII that a candidate may have around it. Postgres
/// keeps many other characters as part of the word before them, such as a
/// combining accent, a zero-width space or an emoji's variation selector.
const TYPOGRAPHIC: &str = "“”‘’«»…–—•";

/// Letters outside ASCII that Postgres reads as letters too: Latin with the
/// additions Vietnamese uses, Greek,
/// Cyrillic, Armenian, Hebrew, Arabic, the scripts of India up to Tamil, Thai,
/// Japanese, Chinese and Korean. It drops many others, such as `Ⓐ`, `ๆ` and
/// letters newer than its C library, or makes them lowercase differently.
const READ_ALIKE: &[std::ops::RangeInclusive<char>] = &[
    'À'..='ƚ',
    'Ɯ'..='ɏ',
    'Ḁ'..='ỿ',
    'Ͱ'..='ۿ',
    'ऀ'..='\u{bff}',
    'ก'..='ฮ',
    'ะ'..='ๅ',
    '぀'..='ヿ',
    '一'..='\u{9fef}',
    '가'..='힣',
];

/// Every run of letters and digits in `text`, in order.
pub(super) fn words(text: &str) -> Vec<Word> {
    let mut words = Vec::new();
    // Postgres drops a tag such as `<deploy>` or `<img hidden wide>` with every
    // word in it, so nothing from the first `<` to the last `>` is a candidate.
    // Not all of that is a tag, but only Postgres's parser can tell.
    let mut tag_ends = text.matches('>').count();
    let mut tag_started = false;
    // It also drops everything from `<script` or `<style` to the closing tag,
    // or to the end of the message, so nothing after either is a candidate.
    let mut code_started = false;
    for token in text.split_whitespace() {
        tag_started |= token.contains('<');
        let lower = token.to_ascii_lowercase();
        code_started |= lower.contains("<script") || lower.contains("<style");
        let in_tag = tag_started && tag_ends > 0 || code_started;
        tag_ends -= token.matches('>').count();
        let runs: Vec<&str> = token
            .split(|c: char| !c.is_alphanumeric())
            .filter(|run| !run.is_empty())
            .collect();
        let alone = runs.len() == 1
            && !in_tag
            && !token.contains('@')
            && !hidden_from_postgres(token, runs[0]);
        for run in runs {
            let text = run.to_lowercase();
            let candidate = alone && searchable(&text);
            words.push(Word {
                position: words.len() as u32,
                text,
                candidate,
            });
        }
    }
    words
}

/// Whether Postgres stores `token`, whose only word is `word`, as something a
/// search for `word` doesn't match: a path (`/deploy`, `~deploy`), an entity
/// (`&deploy;`), a signed number and the rest (`-3rd`), or the word with what
/// follows it (`deploy._`, or `deploy` and a zero-width space). So is a word
/// with `İ` or `Σ`, which Postgres and Rust make lowercase differently.
/// Rejects a few harmless tokens too, such as `deploy/`.
fn hidden_from_postgres(token: &str, word: &str) -> bool {
    token.contains(['/', '~', '&'])
        || token.contains("._")
        || word.contains(['İ', 'Σ'])
        || token
            .contains(|c: char| !c.is_ascii() && !c.is_alphanumeric() && !TYPOGRAPHIC.contains(c))
        || word.starts_with(|c: char| c.is_ascii_digit()) && token.contains(['+', '-'])
        || split_by_postgres(word)
}

/// Whether Postgres stores `word` as several words, or without some of its
/// characters: it reads `7e3fa` as the number `7e3` and `fa`, and `km²` as
/// `km`. A search in `prefix` mode finds nothing when one of the parts is
/// shorter than three characters. Rejects words with long parts too.
fn split_by_postgres(word: &str) -> bool {
    let after_digits = |text: &str| text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let exponent = &word[word.len() - after_digits(word)..];
    let number_first = exponent.len() < word.len()
        && exponent.strip_prefix(['e', 'E']).is_some_and(|power| {
            let rest = after_digits(power);
            0 < rest && rest < power.len()
        });
    number_first
        || word.contains(|c: char| {
            !(c.is_ascii() || c.is_alphabetic() && READ_ALIKE.iter().any(|r| r.contains(&c)))
        })
}

fn searchable(word: &str) -> bool {
    (MIN_WORD_CHARS..=MAX_WORD_CHARS).contains(&word.chars().count())
        && word.chars().any(char::is_alphabetic)
        && STOPWORDS.binary_search(&word).is_err()
}

/// The distinct candidate words of `words`, each at its first position.
pub(super) fn candidates(words: &[Word]) -> Vec<&Word> {
    let mut seen = HashSet::new();
    words
        .iter()
        .filter(|word| word.candidate && seen.insert(word.text.as_str()))
        .collect()
}

/// `word` with its diacritics folded away, if it has any and what is left
/// is all ASCII and long enough to search for.
pub(super) fn fold_accents(word: &str) -> Option<String> {
    let mut folded = String::with_capacity(word.len());
    for c in word.chars() {
        if c.is_ascii() {
            folded.push(c);
        } else {
            let (ascii, _) = FOLDED_LETTERS
                .iter()
                .find(|(_, letters)| letters.contains(c))?;
            folded.push_str(ascii);
        }
    }
    (folded != word && folded.chars().count() >= MIN_WORD_CHARS).then_some(folded)
}

/// The `url` query for each link in `text`: its host, without the scheme or
/// `www.`, and its longest path segment. `None` for a link without a
/// segment of three characters.
pub(super) fn link_queries(text: &str) -> Vec<Option<String>> {
    // ASCII lowercasing keeps every byte offset.
    let lower = text.to_ascii_lowercase();
    let mut queries = Vec::new();
    let mut from = 0;
    while let Some(found) = lower[from..].find("http") {
        let start = from + found;
        from = start + "http".len();
        let rest = &lower[from..];
        let Some(rest) = rest
            .strip_prefix("s://")
            .or_else(|| rest.strip_prefix("://"))
        else {
            continue;
        };
        let start = lower.len() - rest.len();
        let end = rest
            .find(|c: char| c.is_whitespace() || "<>()[]{}\"'`|\\".contains(c))
            .map_or(lower.len(), |end| start + end);
        let link = text[start..end].trim_end_matches(|c: char| ".,;:!?*_~".contains(c));
        queries.push(link_query(link));
        from = end;
    }
    queries
}

/// The query for `link`, which has no scheme.
fn link_query(link: &str) -> Option<String> {
    let end = link.find(['/', '?', '#']).unwrap_or(link.len());
    let (authority, rest) = link.split_at(end);
    let host = authority.split(':').next()?.to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    if !host.contains('.') || host.contains('@') {
        return None;
    }
    let path = rest.split(['?', '#']).next()?;
    // The first of the longest.
    let segment = path.split('/').rev().max_by_key(|s| s.chars().count())?;
    (segment.chars().count() >= MIN_WORD_CHARS).then(|| format!("{host} {segment}"))
}

/// `text` as compared for duplicates: lowercased, with runs of whitespace
/// made one space.
pub(super) fn normalized(text: &str) -> String {
    text.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate_words(text: &str) -> Vec<String> {
        candidates(&words(text))
            .into_iter()
            .map(|word| word.text.clone())
            .collect()
    }

    #[test]
    fn stopwords_can_be_looked_up() {
        assert!(STOPWORDS.is_sorted());
    }

    #[test]
    fn candidates_leave_out_words_a_query_should_not_use() {
        assert_eq!(
            candidate_words(
                "The **Deploy** of v2 at 1234 or 12:30, ask @jordan: deploy (rollback) \
                 https://example.org/docs/intro crates/foo/bar.rs snake_case don't Café!"
            ),
            ["deploy", "ask", "rollback", "café"]
        );
        assert!(candidate_words(&"a".repeat(31)).is_empty());
        assert_eq!(candidate_words(&"a".repeat(30)).len(), 1);
    }

    #[test]
    fn words_postgres_would_miss_are_no_candidates() {
        for text in [
            "/deploy",
            "./build",
            "build/",
            "~deploy",
            "~/deploy",
            "<rollback>",
            "</deploy>",
            "&deploy;",
            "-3rd",
            "(+2x)",
            "<img hidden wide>",
            "<script osprey tonight",
            "`<STYLE>` osprey tonight",
            "_deploy._",
            "__deploy.__",
            "deploy\u{200b}",
            "resume\u{301}",
            "İstanbul",
            "ΟΔΟΣ",
            "7e3fa",
            "3E2b",
            "km²",
            "Ⓐbc",
        ] {
            assert_eq!(candidate_words(text), [""; 0], "{text}");
        }
        assert_eq!(
            candidate_words("“deploy” ‘rollback’… osprey— a <scr tamsin"),
            ["deploy", "rollback", "osprey", "scr", "tamsin"]
        );
        assert_eq!(
            candidate_words("(deploy) **build** `cargo` #osprey -tamsin .env $path wait: 3rd"),
            ["deploy", "build", "cargo", "osprey", "tamsin", "env", "path", "wait", "3rd"]
        );
        // Numbers and words that only look like `7e3fa`.
        assert_eq!(
            candidate_words("1e5 7e3 5ea 12ex a7e3f"),
            ["1e5", "7e3", "5ea", "12ex", "a7e3f"]
        );
        assert_eq!(
            candidate_words("Tiếng Việt café"),
            ["tiếng", "việt", "café"]
        );
        // Without a `>` after it, a `<` starts no tag.
        assert_eq!(candidate_words("ship it <3 osprey"), ["ship", "osprey"]);
    }

    #[test]
    fn positions_count_every_run() {
        let words = words("see foo/bar then Deploy");
        let deploy = words.last().unwrap();
        assert_eq!((deploy.position, deploy.text.as_str()), (4, "deploy"));
        assert!(!words[1].candidate && !words[2].candidate);
    }

    #[test]
    fn only_words_that_fold_to_ascii_are_folded() {
        assert_eq!(fold_accents("café").as_deref(), Some("cafe"));
        assert_eq!(fold_accents("straße").as_deref(), Some("strasse"));
        for word in ["cafe", "été", "日本語", "кофе", "naïve日"] {
            let folded = fold_accents(word);
            assert_eq!(folded.is_some(), word == "été", "{word}: {folded:?}");
        }
        assert_eq!(fold_accents("éa"), None, "too short once folded");
    }

    #[test]
    fn links_become_a_host_and_their_longest_segment() {
        let queries = link_queries(
            "[docs](https://www.Example.org/a/Search-Guide/x?q=longer-than-all#frag), \
             HTTP://example.com:8080/one/two. https://example.net/ and httpd, \
             https://user@example.org/secret-path https://localhost/abc/def",
        );
        assert_eq!(
            queries,
            [
                Some("example.org Search-Guide".to_string()),
                Some("example.com one".to_string()),
                None,
                None,
                None,
            ]
        );
    }

    #[test]
    fn same_text_ignores_case_and_spacing_only() {
        assert_eq!(normalized(" Ship  it\nNOW "), normalized("ship it now"));
        assert_ne!(normalized("ship it now"), normalized("ship it now!"));
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::*;

    /// A candidate Postgres can't find makes a probe it always loses.
    #[tokio::test]
    #[ignore = "requires Postgres"]
    async fn postgres_finds_every_candidate_whatever_punctuation_is_around_it() {
        let url = std::env::var("BUZZ_TEST_DATABASE_URL").unwrap_or_else(|_| {
            "postgres://buzz:buzz_dev@localhost:5432/buzz".into() // sadscan:disable np.postgres.1 -- local test-only credentials
        });
        let pool = sqlx::PgPool::connect(&url).await.expect("connect");
        let around: Vec<String> = ('!'..='~')
            .filter(char::is_ascii_punctuation)
            .map(String::from)
            .chain([String::new()])
            .collect();
        let mut messages = Vec::new();
        let around_words = ["deploy", "v2x", "3rd", "1e5", "café"];
        for word in around_words {
            for before in &around {
                for after in &around {
                    messages.push(format!("osprey {before}{word}{after} tonight"));
                    // `~deploy` is a path only where a message starts.
                    messages.push(format!("{before}{word}{after} tonight"));
                    // Both on one side, as in `_deploy._`.
                    messages.push(format!("_{word}{before}{after} tonight"));
                }
            }
        }
        for c in '\u{80}'..='\u{ffff}' {
            messages.push(format!("osprey deploy{c} tonight"));
            messages.push(format!("osprey {c}deploy tonight"));
            // Short enough that a part would be too short in prefix mode.
            if c.is_alphanumeric() {
                messages.push(format!("osprey ab{c} {c}ab a{c}b tonight"));
            }
        }
        // Postgres reads the start of some as a number, as in `7e3fa`.
        let mut mixed = vec![String::new()];
        for _ in 0..6 {
            let longer = mixed
                .iter()
                .flat_map(|word| ["7", "e", "f", "é"].map(|c| format!("{word}{c}")));
            mixed = longer.chain([String::new()]).collect();
            mixed.sort();
            mixed.dedup();
        }
        messages.extend(mixed.iter().map(|word| format!("osprey {word} tonight")));
        // Tags can hold several words.
        for message in [
            "ship <img hidden wide> today",
            "map Vec<Key osprey> tonight",
            "see <!-- draft > osprey --> tonight",
            "note <b title=\"one > two\" hidden> osprey",
            "less < more osprey and more > less",
            "add a `<script>` tag to the header",
            "see <Style osprey tonight",
            "note <script>osprey</script> tonight",
            "fly to İstanbul or ΟΔΟΣ tonight",
        ] {
            messages.push(message.into());
        }
        let (mut texts, mut candidates) = (Vec::new(), Vec::new());
        for message in &messages {
            for word in words(message).into_iter().filter(|word| word.candidate) {
                texts.push(message.clone());
                candidates.push(word.text);
            }
        }
        // Most punctuation around a word leaves it a candidate.
        let inside = |word: &&String| around_words.contains(&word.as_str());
        let kept = candidates.iter().filter(inside).count();
        assert!(kept > 10_000, "{kept}");

        // As the `events.search_tsv` column and a full-text search read them.
        let missed: Vec<(String, String)> = sqlx::query_as(
            "SELECT text, word FROM unnest($1::text[], $2::text[]) AS t(text, word) \
             WHERE NOT to_tsvector('simple', text) @@ websearch_to_tsquery('simple', word)",
        )
        .bind(&texts)
        .bind(&candidates)
        .fetch_all(&pool)
        .await
        .expect("search every message");
        assert!(missed.is_empty(), "{}: {missed:?}", missed.len());

        // As a search in prefix mode reads the last word of its text, whole
        // or half typed: every part is the start of a word, and one shorter
        // than three characters makes the search find nothing.
        let mut typed = candidates.clone();
        let halves = |word: &String| super::super::probes::first_half(word);
        for (text, half) in texts.clone().into_iter().zip(candidates.iter().map(halves)) {
            if let Some(half) = half {
                texts.push(text);
                typed.push(half);
            }
        }
        let missed: Vec<(String, String)> = sqlx::query_as(
            "SELECT text, word FROM unnest($1::text[], $2::text[]) AS t(text, word), \
             LATERAL (SELECT min(char_length(part)) AS shortest, \
                 string_agg(quote_literal(part) || ':*', ' & ')::tsquery AS query \
                 FROM unnest(tsvector_to_array(to_tsvector('simple', word))) AS part) AS parts \
             WHERE shortest IS NULL OR shortest < 3 OR NOT to_tsvector('simple', text) @@ query",
        )
        .bind(&texts)
        .bind(&typed)
        .fetch_all(&pool)
        .await
        .expect("search every message in prefix mode");
        assert!(missed.is_empty(), "{}: {missed:?}", missed.len());
    }
}
