//! Which `@name`s in a message the desktop renders as a person's tag.
//!
//! A port of `profileMentionParts` in buzz-app's
//! `src/features/messages/profile-mentions.ts`, so `messages send` can refuse
//! an `@name` that would notify someone but show as plain text. It keeps the
//! renderer's rules: exact case for names, any case for a verified username,
//! a hyphen or `.word` continuing a username, the ` (<64-hex pubkey>)`
//! namesake qualifier, and its code, link and URL exclusions.

use std::collections::{HashMap, HashSet};

/// A tagged person as the renderer knows them.
pub(super) struct Person<'a> {
    /// Lowercase hex pubkey.
    pub pubkey: &'a str,
    /// Every name their tag binds by: their shown name and verified names.
    pub names: Vec<&'a str>,
    /// Their checked verified username.
    pub handle: Option<&'a str>,
}

/// The tags `text` renders among `people`: each one's `@` offset and pubkey.
pub(super) fn bound_mentions(text: &str, people: &[Person<'_>]) -> Vec<(usize, String)> {
    let mut names: Vec<(&str, HashSet<&str>)> = Vec::new();
    let mut handles: HashMap<String, HashSet<&str>> = HashMap::new();
    for person in people {
        if let Some(handle) = person.handle {
            handles
                .entry(handle.to_lowercase())
                .or_default()
                .insert(person.pubkey);
        }
        for name in person.names.iter().copied() {
            if name.is_empty() || name.contains(['\r', '\n']) {
                continue;
            }
            match names.iter_mut().find(|(known, _)| *known == name) {
                Some((_, keys)) => {
                    keys.insert(person.pubkey);
                }
                None => names.push((name, HashSet::from([person.pubkey]))),
            }
        }
    }
    // Every username continues past a hyphen, so none names anyone before one.
    let usernames: HashSet<&String> = handles.keys().collect();
    // Ambiguous long names still consume their span, never a shorter prefix.
    names.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));

    let ci = |at: usize, name: &str| {
        text.get(at..at + name.len())
            .is_some_and(|s| s.to_lowercase() == name.to_lowercase())
    };
    let fits = |at: usize, name: &str| {
        let rest = &text[at + name.len()..];
        let mut chars = rest.chars();
        let next = chars.next();
        let continues = match next {
            Some('-') => true,
            Some('.') => chars.next().is_some_and(|c| word(c) || c == '-'),
            _ => false,
        };
        !next.is_some_and(word) && !(continues && usernames.contains(&name.to_lowercase()))
    };

    let mut bound = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let protected = protected_end(text, i);
        if protected > i {
            i = protected;
            continue;
        }
        if !mention_start(text, i) {
            i += text[i..].chars().next().map_or(1, char::len_utf8);
            continue;
        }
        let at = i + 1;
        // A qualified span names its signed key, so its name may differ in case.
        let qualified = names.iter().find_map(|(name, keys)| {
            let hex = qualifier(text.get(at + name.len()..).filter(|_| ci(at, name))?)?;
            keys.contains(hex.as_str())
                .then(|| (hex, name.len() + 2 + 64 + 1))
        });
        if let Some((hex, len)) = qualified {
            bound.push((i, hex));
            i = at + len;
            continue;
        }
        let named = names
            .iter()
            .find(|(name, _)| text[at..].starts_with(name) && fits(at, name));
        let reads = |name: &str| ci(at, name) && fits(at, name);
        // A verified handle, in any case, outranks a namesake's other name;
        // only a longer name outranks it.
        let handle = handles
            .iter()
            .filter(|(handle, _)| reads(handle))
            .max_by_key(|(handle, _)| handle.len());
        let longer = handle.and_then(|(handle, _)| {
            names
                .iter()
                .find(|(name, _)| name.len() > handle.len() && reads(name))
        });
        let empty = HashSet::new();
        let candidate: Option<(usize, &HashSet<&str>)> = match (longer, handle) {
            (Some((longer, _)), Some((handle, _))) => Some(match named {
                Some((name, keys)) if name.len() > handle.len() => (name.len(), keys),
                _ => (longer.len(), &empty),
            }),
            (None, Some((handle, keys))) => Some((handle.len(), keys)),
            _ => named.map(|(name, keys)| (name.len(), keys)),
        };
        let Some((len, keys)) = candidate else {
            i += 1;
            continue;
        };
        let end = at + len;
        // A qualifier no signed key with this name carries stays literal.
        if qualifier(&text[end..]).is_some() {
            i = end + 2 + 64 + 1;
            continue;
        }
        if let [key] = keys.iter().collect::<Vec<_>>().as_slice() {
            bound.push((i, key.to_string()));
        }
        i = end;
    }
    bound
}

/// The offset of every `@` the renderer could read as a mention: outside
/// code, links and URLs, and not after a word character, `@`, `/` or `\\`.
pub(super) fn mention_starts(text: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let protected = protected_end(text, i);
        if protected > i {
            i = protected;
            continue;
        }
        if mention_start(text, i) {
            starts.push(i);
        }
        i += text[i..].chars().next().map_or(1, char::len_utf8);
    }
    starts
}

fn mention_start(text: &str, i: usize) -> bool {
    let before = text[..i].chars().next_back();
    text[i..].starts_with('@') && !before.is_some_and(|c| word(c) || matches!(c, '@' | '/' | '\\'))
}

/// `\p{L}\p{N}_`.
fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The lowercase pubkey of a leading ` (<64 hex>)` namesake qualifier.
fn qualifier(rest: &str) -> Option<String> {
    let hex = rest.strip_prefix(" (")?.get(..64)?;
    (hex.bytes().all(|b| b.is_ascii_hexdigit()) && rest[2 + 64..].starts_with(')'))
        .then(|| hex.to_ascii_lowercase())
}

/// The end of code, a link or a URL starting at `start`, or `start` itself.
fn protected_end(text: &str, start: usize) -> usize {
    let rest = &text[start..];
    if start == 0 || text[..start].ends_with('\n') {
        let line_end = text[start..].find('\n').map(|n| start + n);
        let spaces = rest.len() - rest.trim_start_matches(' ').len();
        if spaces >= 4 || (spaces <= 3 && rest[spaces..].starts_with('\t')) {
            return line_end.map_or(text.len(), |end| end + 1);
        }
        if spaces <= 3 {
            let body = &rest[spaces..];
            let fence_char = body.chars().next().filter(|c| matches!(c, '`' | '~'));
            if let Some(fence_char) = fence_char {
                let len = body.len() - body.trim_start_matches(fence_char).len();
                if len >= 3 {
                    let Some(line_end) = line_end else {
                        return text.len();
                    };
                    // Fences close only on a delimiter-only line with the
                    // same character and at least the opening length.
                    let mut offset = line_end + 1;
                    for line in text[line_end + 1..].split_inclusive('\n') {
                        let content = line.trim_end_matches('\n');
                        let trimmed = content.trim_end_matches('\r');
                        let indent = trimmed.len() - trimmed.trim_start_matches(' ').len();
                        let tail = &trimmed[indent..];
                        let run = tail.len() - tail.trim_start_matches(fence_char).len();
                        if indent <= 3
                            && run >= len
                            && tail[run..].trim_matches([' ', '\t']).is_empty()
                        {
                            return offset + content.len();
                        }
                        offset += line.len();
                    }
                    return text.len();
                }
            }
        }
    }
    let first = rest.chars().next();
    let boundary = start == 0
        || text[..start]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_whitespace() || matches!(c, '<' | '(' | '['));
    if !matches!(first, Some('`' | '~' | '[' | '!')) && !boundary {
        return start;
    }
    let ticks = rest.len() - rest.trim_start_matches('`').len();
    let tildes = rest.len() - rest.trim_start_matches('~').len();
    let span = if ticks > 0 {
        &rest[..ticks]
    } else if tildes >= 3 {
        &rest[..tildes]
    } else {
        ""
    };
    if !span.is_empty() {
        return text[start + span.len()..]
            .find(span)
            .map_or(text.len(), |n| start + span.len() + n + span.len());
    }
    if rest.starts_with('[') || rest.starts_with("![") {
        if let Some(end) = link_end(text, start) {
            return end;
        }
    }
    let scheme = ["mailto:", "nostr:"]
        .iter()
        .find(|s| {
            rest.get(..s.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(s))
        })
        .map(|s| s.len())
        .or_else(|| {
            let name = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')))
                .unwrap_or(rest.len());
            (name > 0
                && rest.starts_with(|c: char| c.is_ascii_alphabetic())
                && rest[name..].starts_with("://"))
            .then_some(name + 3)
        });
    let Some(scheme) = scheme else {
        return start;
    };
    let body = rest[scheme..]
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '`'))
        .unwrap_or(rest.len() - scheme);
    if body == 0 {
        start
    } else {
        start + scheme + body
    }
}

/// The end of the inline or reference link at `start` (`[label](dest)` or
/// `[label][ref]`, also after `!`). A label ends at the first `]` on its line
/// and a destination at the first `)`.
fn link_end(text: &str, start: usize) -> Option<usize> {
    let find = |from: usize, stop: char| {
        text.get(from..)?
            .find([stop, '\n'])
            .map(|n| from + n)
            .filter(|&at| text[at..].starts_with(stop))
    };
    let label = find(
        start + if text[start..].starts_with('!') { 2 } else { 1 },
        ']',
    )?;
    let after = &text[label + 1..];
    if after.starts_with('(') {
        find(label + 2, ')').map(|end| end + 1)
    } else if after.starts_with('[') {
        find(label + 2, ']').map(|end| end + 1)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{bound_mentions, mention_starts, Person};

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn will() -> Person<'static> {
        Person {
            pubkey: A,
            names: vec!["Will Pfleger", "wpfleger"],
            handle: Some("wpfleger"),
        }
    }

    fn tags(text: &str, people: &[Person<'_>]) -> Vec<String> {
        let mut tagged: Vec<String> = bound_mentions(text, people)
            .into_iter()
            .map(|(_, pubkey)| pubkey)
            .collect();
        tagged.sort();
        tagged.dedup();
        tagged
    }

    #[test]
    fn verified_names_tag_and_a_stale_kind0_name_does_not() {
        for text in [
            "hi @Will Pfleger!",
            "hi @wpfleger",
            "hi @WPFLEGER.",
            "(@wpfleger)",
        ] {
            assert_eq!(tags(text, &[will()]), vec![A], "{text}");
        }
        for text in [
            "hi @Will",
            "hi @will pfleger",
            "a@wpfleger",
            "@wpfleger-bot",
            "`@wpfleger`",
            "[@wpfleger](https://x.test)",
            "https://x.test/@wpfleger",
            "    @wpfleger",
            "```\n@wpfleger\n```",
        ] {
            assert!(tags(text, &[will()]).is_empty(), "{text}");
        }
        assert_eq!(tags("```\ncode\n```\n@wpfleger", &[will()]), vec![A]);
    }

    #[test]
    fn mention_starts_skip_code_links_and_words() {
        assert_eq!(mention_starts("(@a) b@c `@d` @e NOSTR:@f"), vec![1, 14]);
    }

    #[test]
    fn namesakes_tag_only_with_the_pubkey_qualifier() {
        let people = [
            Person {
                pubkey: A,
                names: vec!["Sam"],
                handle: None,
            },
            Person {
                pubkey: B,
                names: vec!["Sam"],
                handle: None,
            },
        ];
        assert!(tags("@Sam", &people).is_empty());
        assert_eq!(
            tags(&format!("@sam ({})", B.to_uppercase()), &people),
            vec![B]
        );
        let stranger = "c".repeat(64);
        assert!(tags(&format!("@Sam ({stranger})"), &people).is_empty());
    }

    #[test]
    fn a_handle_outranks_a_namesakes_name_but_not_a_longer_one() {
        let people = [
            will(),
            Person {
                pubkey: B,
                names: vec!["wpfleger", "wpfleger jr"],
                handle: None,
            },
        ];
        assert_eq!(tags("@wpfleger", &people), vec![A]);
        assert_eq!(tags("@wpfleger jr", &people), vec![B]);
        assert!(tags("@WPFLEGER JR", &people).is_empty());
    }
}
