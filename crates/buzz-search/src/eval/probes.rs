//! Building a probe's query from its message, and rebuilding it later from
//! the word positions a report saved.

use std::cmp::Reverse;
use std::collections::HashMap;

use buzz_db::search_eval::EvalMessage;
use rand::{rngs::StdRng, seq::SliceRandom, SeedableRng};
use serde::{Deserialize, Serialize};

use super::stems::singular;
use super::text::{self, Word};
use crate::backend::uses_search_syntax;
use crate::SearchMode;

/// Fewest characters in a word a `partial` or `partial1` query cuts in
/// half. Half of it is still the three characters Postgres needs to match a
/// prefix.
const MIN_CUT_WORD_CHARS: usize = 6;

/// Fewest distinct candidate words in a message that becomes a target.
pub(super) const MIN_CANDIDATES: usize = 3;

/// How a probe's query is made from its message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Shape {
    /// The two rarest words.
    Rare2,
    /// The three rarest words.
    Rare3,
    /// The words of `rare2` in prefix mode, which the app uses for most
    /// searches: the last one may be the start of a longer word.
    Prefix2,
    /// The words of `rare3`, searched for the same way.
    Prefix3,
    /// The two rarest words, the last one half typed.
    Partial,
    /// The rarest word, half typed.
    Partial1,
    /// A word without its diacritics, and the next rarest word.
    Accent,
    /// The singular of a plural in the message, and the next rarest word.
    Stem,
    /// A link's host and longest path segment.
    Url,
}

impl Shape {
    /// Every shape, in report order.
    pub const ALL: [Self; 9] = [
        Self::Rare2,
        Self::Rare3,
        Self::Prefix2,
        Self::Prefix3,
        Self::Partial,
        Self::Partial1,
        Self::Accent,
        Self::Stem,
        Self::Url,
    ];

    /// The name reports and metrics use.
    pub fn label(self) -> &'static str {
        match self {
            Self::Rare2 => "rare2",
            Self::Rare3 => "rare3",
            Self::Prefix2 => "prefix2",
            Self::Prefix3 => "prefix3",
            Self::Partial => "partial",
            Self::Partial1 => "partial1",
            Self::Accent => "accent",
            Self::Stem => "stem",
            Self::Url => "url",
        }
    }

    /// The search mode its queries run in.
    pub fn mode(self) -> SearchMode {
        match self {
            Self::Prefix2 | Self::Prefix3 | Self::Partial | Self::Partial1 => SearchMode::Prefix,
            Self::Rare2 | Self::Rare3 | Self::Accent | Self::Stem | Self::Url => {
                SearchMode::FullText
            }
        }
    }
}

/// Which part of the message makes the query. With the message's text, it
/// rebuilds the query, so neither has to be stored.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Selector {
    /// Positions of the chosen words among the message's runs of letters
    /// and digits. The word an `accent` or `stem` query changes is first.
    Words(Vec<u32>),
    /// Position of the link among the message's links.
    Url(u32),
}

/// A search whose right answer is known: the message it was made from. Its
/// community is the report's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probe {
    /// The message the query came from.
    pub event_id: EventId,
    /// When that message was created, in Unix seconds. Events are looked up
    /// by id and time.
    pub created_at: i64,
    /// How the query is made.
    pub shape: Shape,
    /// From which part of the message.
    pub selector: Selector,
    /// The seed of the run that chose it.
    pub seed: u64,
}

/// An event id, as hex in reports.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventId(pub [u8; 32]);

impl std::fmt::Debug for EventId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl Serialize for EventId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(self.0))
    }
}

impl<'de> Deserialize<'de> for EventId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let mut id = [0; 32];
        hex::decode_to_slice(&text, &mut id).map_err(serde::de::Error::custom)?;
        Ok(Self(id))
    }
}

/// How many messages of the corpus hold each word. Counted over the sample
/// rather than read from an engine's index, so the choice of words favors
/// neither engine.
#[derive(Debug, Default)]
pub(super) struct Rarity(HashMap<String, u32>);

impl Rarity {
    pub(super) fn of<'a>(corpus: impl IntoIterator<Item = &'a EvalMessage>) -> Self {
        let mut counts = HashMap::new();
        for message in corpus {
            let mut words: Vec<_> = text::words(&message.text)
                .into_iter()
                .map(|word| word.text)
                .collect();
            words.sort_unstable();
            words.dedup();
            for word in words {
                *counts.entry(word).or_insert(0) += 1;
            }
        }
        Self(counts)
    }

    /// The candidate words of `words`, rarest first. Ties go to the longer
    /// word, then to the earlier one.
    pub(super) fn rarest<'a>(&self, words: &'a [Word]) -> Vec<&'a Word> {
        let mut candidates = text::candidates(words);
        candidates.sort_by_key(|word| {
            (
                self.0.get(&word.text).copied().unwrap_or(0),
                Reverse(word.text.chars().count()),
                word.position,
            )
        });
        candidates
    }
}

/// The part of `text` that makes a `shape` query, or `None` when the
/// message doesn't fit the shape.
pub(super) fn select(shape: Shape, text: &str, rarity: &Rarity) -> Option<Selector> {
    let words = text::words(text);
    let rarest = rarity.rarest(&words);
    if rarest.len() < MIN_CANDIDATES {
        return None;
    }
    let first = |n: usize| Some(rarest.iter().take(n).map(|word| word.position).collect());
    // The rarest word that fits, then the rarest other word.
    let with_next = |fits: &dyn Fn(&Word) -> bool| {
        let chosen = rarest.iter().find(|word| fits(word))?;
        let next = rarest.iter().find(|word| word.text != chosen.text)?;
        Some(vec![chosen.position, next.position])
    };
    let positions = match shape {
        Shape::Rare2 | Shape::Prefix2 | Shape::Partial => first(2),
        Shape::Rare3 | Shape::Prefix3 => first(3),
        Shape::Partial1 => rarest
            .iter()
            .find(|word| word.text.chars().count() >= MIN_CUT_WORD_CHARS)
            .map(|word| vec![word.position]),
        Shape::Accent => with_next(&|word| folded_away(word, &words).is_some()),
        Shape::Stem => with_next(&|word| singular_missing(word, &words).is_some()),
        Shape::Url => {
            let link = text::link_queries(text).iter().position(Option::is_some)?;
            let selector = Selector::Url(link as u32);
            return query(shape, &selector, text).map(|_| selector);
        }
    };
    let selector = Selector::Words(positions?);
    query(shape, &selector, text).map(|_| selector)
}

/// The query `selector` makes from `text`, or `None` when the text no
/// longer fits. Building a probe and rebuilding it later both come through
/// here, so they can't disagree.
pub(super) fn query(shape: Shape, selector: &Selector, text: &str) -> Option<String> {
    let query = match (shape, selector) {
        (Shape::Url, Selector::Url(link)) => text::link_queries(text)
            .into_iter()
            .nth(*link as usize)
            .flatten()?,
        (Shape::Url, _) | (_, Selector::Url(_)) => return None,
        (_, Selector::Words(positions)) => word_query(shape, positions, &text::words(text))?,
    };
    // Postgres serves such a search whatever the setting, so it would
    // compare Postgres with itself.
    (shape.mode() == SearchMode::Prefix || !uses_search_syntax(&query)).then_some(query)
}

fn word_query(shape: Shape, positions: &[u32], words: &[Word]) -> Option<String> {
    let expected = match shape {
        Shape::Rare3 | Shape::Prefix3 => 3,
        Shape::Partial1 => 1,
        _ => 2,
    };
    if positions.len() != expected {
        return None;
    }
    let mut chosen = Vec::with_capacity(expected);
    for (index, position) in positions.iter().enumerate() {
        let word = words.get(*position as usize).filter(|w| w.candidate)?;
        let text = match (shape, index) {
            (Shape::Accent, 0) => folded_away(word, words)?,
            (Shape::Stem, 0) => singular_missing(word, words)?.to_string(),
            _ => word.text.clone(),
        };
        chosen.push((word.position, text));
    }
    chosen.sort();
    if chosen.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return None;
    }
    if matches!(shape, Shape::Partial | Shape::Partial1) {
        let (_, last) = chosen.last_mut()?;
        *last = first_half(last)?;
    }
    let chosen: Vec<_> = chosen.into_iter().map(|(_, text)| text).collect();
    Some(chosen.join(" "))
}

/// The first half of `word`, if it is long enough to cut.
pub(super) fn first_half(word: &str) -> Option<String> {
    let length = word.chars().count();
    (length >= MIN_CUT_WORD_CHARS).then(|| word.chars().take(length / 2).collect())
}

/// `word` without diacritics, unless the message holds that form too: then
/// Postgres would find the message without folding anything.
fn folded_away(word: &Word, words: &[Word]) -> Option<String> {
    text::fold_accents(&word.text).filter(|folded| !holds(words, folded))
}

/// The singular of `word`, unless the message holds it too.
fn singular_missing(word: &Word, words: &[Word]) -> Option<&'static str> {
    singular(&word.text).filter(|singular| !holds(words, singular))
}

fn holds(words: &[Word], text: &str) -> bool {
    words.iter().any(|word| word.text == text)
}

/// Up to `count` probes of `shape`, taken in turn from each of `strata` so
/// no age or kind of author fills the shape. `seed` alone decides which
/// messages, whatever order they come in.
pub(super) fn build(
    shape: Shape,
    strata: &[Vec<&EvalMessage>],
    rarity: &Rarity,
    count: usize,
    seed: u64,
) -> Vec<Probe> {
    // Each shape draws its own messages.
    let mut rng = StdRng::seed_from_u64(seed ^ (shape as u64 + 1));
    let mut queues: Vec<Vec<&EvalMessage>> = strata
        .iter()
        .map(|stratum| {
            let mut queue = stratum.clone();
            queue.sort_by_key(|message| message.event_id);
            queue.dedup_by_key(|message| message.event_id);
            queue.shuffle(&mut rng);
            queue
        })
        .collect();
    let mut probes = Vec::new();
    while probes.len() < count {
        let mut added = false;
        for queue in &mut queues {
            if probes.len() == count {
                break;
            }
            while let Some(message) = queue.pop() {
                if let Some(selector) = select(shape, &message.text, rarity) {
                    probes.push(Probe {
                        event_id: EventId(message.event_id),
                        created_at: message.created_at,
                        shape,
                        selector,
                        seed,
                    });
                    added = true;
                    break;
                }
            }
        }
        if !added {
            break;
        }
    }
    probes
}

#[cfg(test)]
mod tests {
    use super::*;
    use buzz_db::search::AuthorKind;
    use uuid::Uuid;

    fn message(id: u8, text: &str) -> EvalMessage {
        EvalMessage {
            event_id: [id; 32],
            created_at: 1_700_000_000,
            pubkey: [1; 32],
            author: AuthorKind::Person,
            channel_id: Uuid::nil(),
            text: text.into(),
            edited: false,
        }
    }

    /// A corpus where every word of `common` is in three messages.
    fn rarity(common: &str) -> Rarity {
        let corpus = [message(1, common), message(2, common), message(3, common)];
        Rarity::of(&corpus)
    }

    fn built(shape: Shape, text: &str, rarity: &Rarity) -> Option<String> {
        let selector = select(shape, text, rarity)?;
        Some(query(shape, &selector, text).expect("a selected query rebuilds"))
    }

    #[test]
    fn rarest_words_win_ties_go_to_the_longer_and_queries_keep_text_order() {
        let rarity = rarity("deploy pipeline");
        let text = "deploy the flaky pipeline to osprey tonight";
        assert_eq!(rarity.rarest(&text::words(text))[0].text, "tonight");
        assert_eq!(
            built(Shape::Rare2, text, &rarity).as_deref(),
            Some("osprey tonight")
        );
        assert_eq!(
            built(Shape::Rare3, text, &rarity).as_deref(),
            Some("flaky osprey tonight")
        );
        for (prefix, rare) in [
            (Shape::Prefix2, Shape::Rare2),
            (Shape::Prefix3, Shape::Rare3),
        ] {
            assert_eq!(built(prefix, text, &rarity), built(rare, text, &rarity));
        }
    }

    #[test]
    fn half_typed_words_are_shorter_than_the_word_and_at_least_three_letters() {
        let rarity = rarity("");
        let text = "zebra osprey migration";
        let partial = built(Shape::Partial, text, &rarity).unwrap();
        assert_eq!(partial, "osprey migr");
        assert_eq!(
            built(Shape::Partial1, text, &rarity).as_deref(),
            Some("migr")
        );
        assert_eq!(first_half("osprey").as_deref(), Some("osp"));
        assert_eq!(first_half("zebra"), None);
        // The last word of the pair is too short to cut.
        assert_eq!(built(Shape::Partial, "migration hawks owl", &rarity), None);
    }

    #[test]
    fn accent_and_stem_change_one_word_the_message_lacks_in_that_form() {
        let rarity = rarity("servers");
        assert_eq!(
            built(Shape::Accent, "meet at the café tomorrow morning", &rarity).as_deref(),
            Some("cafe tomorrow")
        );
        assert_eq!(
            built(Shape::Accent, "café or cafe tomorrow morning", &rarity),
            None
        );
        assert_eq!(
            built(Shape::Accent, "встреча завтра утром кофе", &rarity),
            None
        );
        assert_eq!(
            built(
                Shape::Stem,
                "restart those servers tomorrow please",
                &rarity
            )
            .as_deref(),
            Some("server tomorrow")
        );
        assert_eq!(
            built(
                Shape::Stem,
                "restart those servers, not this server",
                &rarity
            ),
            None
        );
    }

    #[test]
    fn a_shape_applies_only_when_the_message_fits() {
        let rarity = rarity("");
        for shape in Shape::ALL {
            assert_eq!(built(shape, "only two", &rarity), None, "{shape:?}");
        }
        assert_eq!(built(Shape::Url, "no link in this message", &rarity), None);
        assert_eq!(
            built(
                Shape::Url,
                "guide: https://www.example.org/docs/search please read",
                &rarity
            )
            .as_deref(),
            Some("example.org search")
        );
    }

    #[test]
    fn a_query_with_search_syntax_is_skipped() {
        let rarity = rarity("");
        let text = "read this guide https://example.org/-excluded today";
        assert_eq!(select(Shape::Url, text, &rarity), None);
        // Quoted words lose their quotes, and `or` is never a word to search.
        assert_eq!(
            built(Shape::Rare3, "\"quoted\" or excluded -negated", &rarity).as_deref(),
            Some("quoted excluded negated")
        );
    }

    #[test]
    fn a_saved_selector_rebuilds_the_query_or_nothing() {
        let selector = Selector::Words(vec![1, 3]);
        let text = "restart osprey during migration";
        assert_eq!(
            query(Shape::Rare2, &selector, text).as_deref(),
            Some("osprey migration")
        );
        assert_eq!(query(Shape::Rare2, &selector, "restart osprey"), None);
        assert_eq!(query(Shape::Rare3, &selector, text), None);
        assert_eq!(query(Shape::Url, &selector, text), None);
        assert_eq!(
            query(Shape::Rare2, &Selector::Words(vec![1, 1]), text),
            None
        );
    }

    #[test]
    fn probes_depend_on_the_seed_and_not_on_the_order_of_messages() {
        let texts: Vec<_> = (0..40)
            .map(|n| message(n, &format!("osprey migration number{n} tonight")))
            .collect();
        let rarity = Rarity::of(&texts);
        let run =
            |messages: Vec<&EvalMessage>, seed| build(Shape::Rare2, &[messages], &rarity, 10, seed);
        let forwards = run(texts.iter().collect(), 7);
        assert_eq!(forwards.len(), 10);
        assert_eq!(forwards, run(texts.iter().rev().collect(), 7));
        assert_ne!(forwards, run(texts.iter().collect(), 8));
    }

    #[test]
    fn probes_are_shared_between_strata() {
        let texts: Vec<_> = (0..40)
            .map(|n| message(n, "osprey migration tonight"))
            .collect();
        let (few, many) = texts.split_at(5);
        let strata = [few.iter().collect(), many.iter().collect::<Vec<_>>()];
        let probes = build(Shape::Rare2, &strata, &Rarity::default(), 20, 1);
        assert_eq!(probes.len(), 20);
        let from_few = probes.iter().filter(|p| p.event_id.0[0] < 5).count();
        assert_eq!(from_few, 5, "a short stratum gives all it has");
    }
}
