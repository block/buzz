//! The canary: a few checked-in messages that an operator posts once to a
//! listed public channel, so the rules can be checked on known text.
//!
//! They are found by made-up words that no other message should hold. The
//! search for them runs on Postgres: found through OpenSearch, a message it
//! failed to index would look like one never posted.

use std::collections::{BTreeMap, HashSet};

use buzz_db::search::AuthorKind;
use buzz_db::search_eval::EvalMessage;
use serde::Deserialize;

use super::text::normalized;
use super::{Engine, EvalError, EvalSearch, Evaluator};
use crate::{SearchMode, SearchSort};

/// The made-up word in every message the filter and newest checks expect.
pub(super) const FILTER_WORD: &str = "zelquora";

/// The two made-up words of the short and the long message.
pub(super) const PAIR_QUERY: &str = "vantrique ostelmar";

const FIXTURE: &str = include_str!("canary.json");

/// Which test identity posts a canary message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CanaryAuthor {
    /// A person.
    Person,
    /// An agent with an owner.
    Agent,
}

impl CanaryAuthor {
    fn kind(self) -> AuthorKind {
        match self {
            Self::Person => AuthorKind::Person,
            Self::Agent => AuthorKind::Agent,
        }
    }
}

/// A message of the canary fixture.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CanaryMessage {
    /// Its name in reports.
    pub key: String,
    /// Who must post it.
    pub author: CanaryAuthor,
    /// Its exact text.
    pub text: String,
}

/// The messages to post, as checked in at `src/eval/canary.json`.
pub fn canary_messages() -> Result<Vec<CanaryMessage>, EvalError> {
    serde_json::from_str(FIXTURE)
        .map_err(|error| EvalError::Invalid(format!("the canary fixture is malformed: {error}")))
}

/// Each text of the fixture, normalized. A message with one of them is the
/// canary's, whoever posted it.
pub(super) fn canary_texts() -> Result<HashSet<String>, EvalError> {
    let messages = canary_messages()?;
    Ok(messages.iter().map(|m| normalized(&m.text)).collect())
}

/// The messages of a [`Canary::Seeded`] that the filter and newest checks
/// expect. The fixture says which: a posted text can differ in case.
pub(super) fn filter_messages(
    seeded: &BTreeMap<String, Vec<EvalMessage>>,
) -> Result<Vec<&EvalMessage>, EvalError> {
    let fixture = canary_messages()?;
    let expected = fixture.iter().filter(|m| m.text.contains(FILTER_WORD));
    Ok(expected
        .filter_map(|m| seeded.get(&m.key))
        .flatten()
        .collect())
}

/// The canary as posted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Canary {
    /// Every message is there: each fixture key with the message or, if it
    /// was posted more than once, messages.
    Seeded(BTreeMap<String, Vec<EvalMessage>>),
    /// Not fit to check rules on, and why.
    Unusable(String),
}

impl Evaluator<'_> {
    /// Find the canary's messages in Postgres. Those after `until` are too
    /// recent to check, and make the canary unusable: the engines rank them
    /// too.
    pub(super) async fn canary(
        &self,
        channels: &[uuid::Uuid],
        until: i64,
    ) -> Result<Canary, EvalError> {
        let mut found = BTreeMap::new();
        for q in [FILTER_WORD, PAIR_QUERY] {
            let mut search = EvalSearch::new(
                q.into(),
                SearchMode::FullText,
                super::invariants::FULL_PAGE,
                channels,
            );
            search.sort = SearchSort::Newest;
            let page = self.page_with_retry(Engine::Postgres, &search).await?;
            if !page.complete(search.per_page) {
                return Ok(Canary::Unusable(
                    "too many messages hold the canary's words".into(),
                ));
            }
            found.extend(page.hits.into_iter().map(|m| (m.event_id, m)));
        }
        Ok(matched(
            &canary_messages()?,
            found.into_values().collect(),
            until,
        ))
    }
}

/// Match `found` against the fixture. A message missing, edited, posted
/// after `until`, or posted by the wrong kind of author makes the canary
/// unusable, and so does any other message that holds its words.
fn matched(fixture: &[CanaryMessage], found: Vec<EvalMessage>, until: i64) -> Canary {
    let mut seeded: BTreeMap<String, Vec<EvalMessage>> = BTreeMap::new();
    let mut strangers = Vec::new();
    for message in found {
        let text = normalized(&message.text);
        let expected = fixture.iter().find(|expected| {
            !message.edited
                && message.created_at <= until
                && normalized(&expected.text) == text
                && expected.author.kind() == message.author
        });
        match expected {
            Some(expected) => seeded
                .entry(expected.key.clone())
                .or_default()
                .push(message),
            None => strangers.push(hex::encode(message.event_id)),
        }
    }
    let missing: Vec<_> = fixture
        .iter()
        .filter(|expected| !seeded.contains_key(&expected.key))
        .map(|expected| expected.key.as_str())
        .collect();
    if !missing.is_empty() {
        return Canary::Unusable(format!(
            "not posted, too recent, edited, or posted by the wrong kind of author: {}",
            missing.join(", ")
        ));
    }
    if !strangers.is_empty() {
        strangers.sort();
        return Canary::Unusable(format!(
            "other messages hold the canary's words: {}",
            strangers.join(", ")
        ));
    }
    Canary::Seeded(seeded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn posted(fixture: &[CanaryMessage]) -> Vec<EvalMessage> {
        fixture
            .iter()
            .enumerate()
            .map(|(n, message)| EvalMessage {
                event_id: [n as u8; 32],
                created_at: n as i64,
                pubkey: [0; 32],
                author: message.author.kind(),
                channel_id: Uuid::nil(),
                text: message.text.clone(),
                edited: false,
            })
            .collect()
    }

    #[test]
    fn the_fixture_holds_what_the_checks_need() {
        let fixture = canary_messages().unwrap();
        let of = |author| {
            fixture
                .iter()
                .filter(|m| m.text.contains(FILTER_WORD) && m.author == author)
                .count()
        };
        assert_eq!((of(CanaryAuthor::Person), of(CanaryAuthor::Agent)), (3, 3));
        let text = |key: &str| {
            let message = fixture.iter().find(|m| m.key == key).unwrap();
            message.text.to_lowercase()
        };
        assert_eq!(text("short").split_whitespace().count(), 3);
        for word in text("short").split_whitespace() {
            assert!(text("long").contains(word), "the long message has {word}");
        }
        assert!(text("long").split_whitespace().count() > 150);
    }

    #[test]
    fn a_missing_changed_or_shared_canary_is_unusable() {
        let fixture = canary_messages().unwrap();
        let all = posted(&fixture);
        assert!(matches!(
            matched(&fixture, all.clone(), 99),
            Canary::Seeded(found) if found.len() == fixture.len()
        ));

        let unusable = |found: Vec<EvalMessage>, reason: &str| match matched(&fixture, found, 99) {
            Canary::Unusable(why) => assert!(why.contains(reason), "{why}"),
            Canary::Seeded(_) => panic!("usable without {reason}"),
        };
        unusable(Vec::new(), "person-1");
        unusable(all[1..].to_vec(), "person-1");
        let mut edited = all.clone();
        edited[1].edited = true;
        unusable(edited, "person-2");
        let mut wrong_author = all.clone();
        wrong_author[3].author = AuthorKind::Person;
        unusable(wrong_author, "agent-1");
        let mut quoted = all.clone();
        quoted.push(EvalMessage {
            event_id: [99; 32],
            text: format!("what is {FILTER_WORD}?"),
            ..all[0].clone()
        });
        unusable(quoted, "other messages");
        // A search without a date limit finds a recent copy too.
        let mut recent = all.clone();
        recent.push(EvalMessage {
            event_id: [98; 32],
            created_at: 100,
            ..all[0].clone()
        });
        unusable(recent, "other messages");
    }

    #[test]
    fn a_canary_posted_twice_is_usable() {
        let fixture = canary_messages().unwrap();
        let mut twice = posted(&fixture);
        let again = twice.iter().cloned().map(|mut message| {
            message.event_id[31] = 1;
            message
        });
        twice.extend(again.collect::<Vec<_>>());
        match matched(&fixture, twice, 99) {
            Canary::Seeded(found) => assert!(found.values().all(|messages| messages.len() == 2)),
            Canary::Unusable(why) => panic!("{why}"),
        }
    }
}
