//! The questions of `search-eval side-by-side`: which engine made which list
//! is never shown.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, Write};
use std::path::Path;

use anyhow::{Context, Result};
use buzz_search::eval::{Author, Engine, EventId, Judgments, Pick, ShownHit, SideBySide};

/// Characters of a message shown, and how many of them come before the first
/// word of the query.
const SNIPPET: usize = 240;
const BEFORE_MATCH: usize = 60;

/// A judge's answer to one comparison.
pub struct Answer {
    pub pick: Pick,
    pub grades: BTreeMap<EventId, u8>,
}

/// Show `shown` with the list of `first` on top, and ask for grades and a
/// pick. `None` when the judge stops or the input ends.
pub fn ask(
    input: &mut impl BufRead,
    out: &mut impl Write,
    shown: &SideBySide,
    first: Engine,
    now: i64,
) -> Result<Option<Answer>> {
    let second = match first {
        Engine::Postgres => Engine::OpenSearch,
        Engine::OpenSearch => Engine::Postgres,
    };
    // A message in both lists has one number, and is graded once.
    let mut numbered: Vec<EventId> = Vec::new();
    writeln!(out, "\nSearch: {}", clean(&shown.query))?;
    for (name, engine) in [("A", first), ("B", second)] {
        writeln!(out, "\nList {name}")?;
        let hits = shown.lists.get(&engine).map_or(&[][..], Vec::as_slice);
        if hits.is_empty() {
            writeln!(out, "  no results")?;
        }
        for hit in hits {
            let number = match numbered.iter().position(|id| *id == hit.event_id) {
                Some(index) => index + 1,
                None => {
                    numbered.push(hit.event_id);
                    numbered.len()
                }
            };
            writeln!(out, "  {number:>2}. {}", line(hit, &shown.query, now))?;
        }
    }

    writeln!(
        out,
        "\nGrade each message: 2 is what the searcher wanted, 1 is related, 0 is not relevant."
    )?;
    let count = numbered.len();
    let prompt = match count {
        1 => "Grade for message 1 (q to stop)".to_owned(),
        _ => format!("Grades for messages 1 to {count}, {count} digits (q to stop)"),
    };
    let grades = prompt_until(input, out, &prompt, |answer| {
        let digits: String = answer.chars().filter(|c| !c.is_whitespace()).collect();
        let grades: Option<Vec<u8>> = digits
            .chars()
            .map(|c| c.to_digit(3).map(|digit| digit as u8))
            .collect();
        grades.filter(|grades| grades.len() == count)
    })?;
    let Some(grades) = grades else {
        return Ok(None);
    };
    let pick = prompt_until(
        input,
        out,
        "Which list better serves someone who typed this search? a, b or t for a tie (q to stop)",
        |answer| match answer.to_ascii_lowercase().as_str() {
            "a" => Some(pick_of(first)),
            "b" => Some(pick_of(second)),
            "t" => Some(Pick::Tie),
            _ => None,
        },
    )?;
    Ok(pick.map(|pick| Answer {
        pick,
        grades: numbered.into_iter().zip(grades).collect(),
    }))
}

fn pick_of(engine: Engine) -> Pick {
    match engine {
        Engine::Postgres => Pick::Postgres,
        Engine::OpenSearch => Pick::OpenSearch,
    }
}

/// Ask until `parse` takes the answer. `None` for `q` or the end of input.
fn prompt_until<T>(
    input: &mut impl BufRead,
    out: &mut impl Write,
    prompt: &str,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<Option<T>> {
    loop {
        write!(out, "{prompt}: ")?;
        out.flush()?;
        let mut answer = String::new();
        if input.read_line(&mut answer)? == 0 || answer.trim().eq_ignore_ascii_case("q") {
            return Ok(None);
        }
        if let Some(parsed) = parse(answer.trim()) {
            return Ok(Some(parsed));
        }
    }
}

fn line(hit: &ShownHit, query: &str, now: i64) -> String {
    let author = match hit.author {
        Author::Person => "person",
        Author::Agent => "agent",
    };
    let hours = (now - hit.created_at).max(0) / 3_600;
    let age = match hours {
        0..48 => format!("{hours} h"),
        _ => format!("{} days", hours / 24),
    };
    format!("[{author}, {age} old] {}", snippet(&hit.text, query))
}

/// The part of `text` around the first word of `query` in it, on one line.
fn snippet(text: &str, query: &str) -> String {
    let text: Vec<char> = clean(text).chars().collect();
    // One character each, so positions in both are the same.
    let lower: String = text
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let words = query.split(|c: char| !c.is_alphanumeric());
    let found = words
        .filter(|word| !word.is_empty())
        .filter_map(|word| lower.find(&word.to_lowercase()))
        .min()
        .map_or(0, |byte| lower[..byte].chars().count());
    // Not past the last full window, so a match at the end has context.
    let start = found
        .saturating_sub(BEFORE_MATCH)
        .min(text.len().saturating_sub(SNIPPET));
    let end = text.len().min(start + SNIPPET);
    let mut snippet: String = text[start..end].iter().collect();
    if start > 0 {
        snippet.insert(0, '…');
    }
    if end < text.len() {
        snippet.push('…');
    }
    snippet
}

/// `text` on one line, without the characters that drive a terminal or
/// reorder what it shows.
fn clean(text: &str) -> String {
    let shown: String = text
        .chars()
        .map(|c| {
            let reorders = matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
            if c.is_control() || reorders {
                ' '
            } else {
                c
            }
        })
        .collect();
    shown.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Read the session at `path`, or `None` if there is none yet.
pub fn read(path: &Path) -> Result<Option<Judgments>> {
    match std::fs::read_to_string(path) {
        Ok(json) => Judgments::from_json(&json)
            .map(Some)
            .with_context(|| format!("cannot use {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Write `session` to `path` whole or not at all: it holds a person's work.
pub fn save(path: &Path, session: &Judgments) -> Result<()> {
    let write = || -> Result<()> {
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(".tmp");
        let mut file = File::create(&temporary)?;
        serde_json::to_writer_pretty(&mut file, session)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    };
    write().with_context(|| format!("cannot save {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(n: u8, text: &str) -> ShownHit {
        ShownHit {
            event_id: EventId([n; 32]),
            created_at: 0,
            author: Author::Person,
            text: text.into(),
        }
    }

    fn shown() -> SideBySide {
        SideBySide {
            query: "marmalade".into(),
            lists: BTreeMap::from([
                (
                    Engine::Postgres,
                    vec![hit(1, "marmalade one"), hit(2, "two")],
                ),
                (
                    Engine::OpenSearch,
                    vec![hit(2, "two"), hit(3, "three\x1b[2J")],
                ),
            ]),
        }
    }

    fn answer(first: Engine, typed: &str) -> (Option<Answer>, String) {
        let mut out = Vec::new();
        let answer = ask(&mut typed.as_bytes(), &mut out, &shown(), first, 3 * 86_400).unwrap();
        (answer, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_lists_have_no_engine_and_the_pick_does() {
        let (first, out) = answer(Engine::Postgres, "2 1 0\na\n");
        let first = first.unwrap();
        assert_eq!(first.pick, Pick::Postgres);
        let grades = [([1; 32], 2), ([2; 32], 1), ([3; 32], 0)];
        assert_eq!(
            first.grades,
            grades.map(|(id, grade)| (EventId(id), grade)).into()
        );
        let shown = out.to_lowercase();
        assert!(
            !shown.contains("postgres") && !shown.contains("opensearch"),
            "{out}"
        );
        assert!(out.contains("[person, 3 days old] marmalade one"), "{out}");
        assert!(!out.contains('\x1b'), "a message can't drive the terminal");

        // The other way round, "a" is OpenSearch.
        let (swapped, _) = answer(Engine::OpenSearch, "110\nA\n");
        assert_eq!(swapped.unwrap().pick, Pick::OpenSearch);
    }

    #[test]
    fn a_wrong_answer_is_asked_again_and_stopping_keeps_nothing() {
        let (tie, out) = answer(Engine::Postgres, "21\n213\n21x\n210\nboth\nt\n");
        assert_eq!(tie.unwrap().pick, Pick::Tie);
        assert_eq!(out.matches("Grades for").count(), 4);
        for stopped in ["q\n", "210\nq\n", "210\n", ""] {
            assert!(answer(Engine::Postgres, stopped).0.is_none(), "{stopped:?}");
        }
    }

    #[test]
    fn a_snippet_is_around_the_first_match() {
        let text = format!("{}\nMarmalade {}", "x ".repeat(200), "y ".repeat(200));
        let snippet = snippet(&text, "jar marmalade");
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
        assert_eq!(snippet.chars().count(), SNIPPET + 2);
        assert_eq!(
            snippet.find("Marmalade"),
            Some(BEFORE_MATCH + '…'.len_utf8())
        );
        assert_eq!(super::snippet("ẞtraße Jar", "jar"), "ẞtraße Jar");
        assert_eq!(super::snippet("", "jar"), "");
    }
}
