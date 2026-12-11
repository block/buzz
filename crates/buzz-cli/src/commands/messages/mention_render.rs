//! Which `@name`s in a message the desktop renders as a person's tag.
//!
//! A port of `profileMentionParts` in buzz-app's
//! `src/features/messages/profile-mentions.ts`. `messages send` both picks
//! its tags and checks them with this one scanner, so what it tags and what
//! it refuses can't disagree. It keeps the renderer's rules: exact case for
//! names, any case for a verified username, a hyphen or `.word` continuing a
//! username, the ` (<64-hex pubkey>)` namesake qualifier, and its code, link
//! and URL exclusions. Case folds per character on both sides.

use std::collections::{BTreeSet, HashMap};

/// A person as the renderer knows them.
pub(super) struct Person<'a> {
    /// Lowercase hex pubkey.
    pub pubkey: &'a str,
    /// Every name their tag binds by.
    pub names: Vec<&'a str>,
    /// Their checked verified username.
    pub handle: Option<&'a str>,
    /// Whether `names` are relay-verified, not self-asserted.
    pub verified: bool,
}

/// One `@` the renderer could read as a mention.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Mention {
    /// The `@` offset.
    pub start: usize,
    pub read: Read,
    /// The pubkeys of verified people whose name reads at `start` but whose
    /// tag loses to a longer name: their username to a longer verified name,
    /// or any verified name to a longer unverified one.
    pub outranked: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Read {
    /// Shows as this person's tag.
    Tag(String),
    /// Names these people, so shows as no one's tag.
    Shared(Vec<String>),
    /// Stays text: a name read in the wrong case, or followed by the
    /// qualifier of a key none of its holders has.
    Literal { qualifier: Option<String> },
    /// Reads no one's name.
    Unknown,
}

struct Name<'a> {
    text: &'a str,
    chars: usize,
    keys: BTreeSet<&'a str>,
}

/// Every mention `text` shows among `people`, in order.
pub(super) fn read_mentions(text: &str, people: &[Person<'_>]) -> Vec<Mention> {
    Index::new(people).read(text)
}

/// The names and handles of `people`, grouped by their first character
/// folded, so each `@` checks only the names that could start there.
pub(super) struct Index<'a> {
    names: Vec<Name<'a>>,
    handles: Vec<Name<'a>>,
    verified: BTreeSet<&'a str>,
    /// Indexes into `names`, longest first, and into `handles`.
    names_by_first: HashMap<char, Vec<usize>>,
    handles_by_first: HashMap<char, Vec<usize>>,
}

pub(super) fn first_folded(text: &str) -> Option<char> {
    text.chars().next()?.to_lowercase().next()
}

impl<'a> Index<'a> {
    pub(super) fn new(people: &[Person<'a>]) -> Self {
        fn add<'a>(
            list: &mut Vec<Name<'a>>,
            seen: &mut HashMap<String, usize>,
            key: String,
            name: &'a str,
            pubkey: &'a str,
        ) {
            match seen.get(&key) {
                Some(&at) => {
                    list[at].keys.insert(pubkey);
                }
                None => {
                    seen.insert(key, list.len());
                    list.push(Name {
                        text: name,
                        chars: name.chars().count(),
                        keys: BTreeSet::from([pubkey]),
                    });
                }
            }
        }
        let (mut names, mut handles) = (Vec::new(), Vec::new());
        let (mut seen_names, mut seen_handles) = (HashMap::new(), HashMap::new());
        for person in people {
            if let Some(handle) = person.handle {
                add(
                    &mut handles,
                    &mut seen_handles,
                    handle.to_lowercase(),
                    handle,
                    person.pubkey,
                );
            }
            for name in person.names.iter().copied() {
                if !name.is_empty() && !name.contains(['\r', '\n']) {
                    add(
                        &mut names,
                        &mut seen_names,
                        name.to_owned(),
                        name,
                        person.pubkey,
                    );
                }
            }
        }
        // Ambiguous long names still consume their span, never a shorter prefix.
        names.sort_by_key(|name: &Name<'_>| std::cmp::Reverse(name.chars));
        let by_first = |list: &[Name<'_>]| {
            let mut map: HashMap<char, Vec<usize>> = HashMap::new();
            for (n, name) in list.iter().enumerate() {
                if let Some(c) = first_folded(name.text) {
                    map.entry(c).or_default().push(n);
                }
            }
            map
        };
        Index {
            names_by_first: by_first(&names),
            handles_by_first: by_first(&handles),
            names,
            handles,
            verified: people
                .iter()
                .filter(|p| p.verified)
                .map(|p| p.pubkey)
                .collect(),
        }
    }

    /// The entries of `list` that could start `rest`, in `list`'s order.
    fn starting<'s>(
        &'s self,
        list: &'s [Name<'a>],
        by_first: &'s HashMap<char, Vec<usize>>,
        rest: &str,
    ) -> impl Iterator<Item = &'s Name<'a>> + 's {
        first_folded(rest)
            .and_then(|c| by_first.get(&c))
            .into_iter()
            .flatten()
            .map(move |&n| &list[n])
    }

    /// Every mention `text` shows, in order.
    pub(super) fn read(&self, text: &str) -> Vec<Mention> {
        let handles_here =
            |at: usize| self.starting(&self.handles, &self.handles_by_first, &text[at..]);
        let is_username = |name: &str| {
            self.starting(&self.handles, &self.handles_by_first, name)
                .any(|h| ci_len(h.text, name) == Some(h.text.len()))
        };
        let fits = |end: usize, name: &str| ends_cleanly(&text[end..], is_username(name));
        let verified = &self.verified;
        // Only a longer name a verified person holds outranks a verified handle.
        let outranks = |name: &Name<'_>, h: &Name<'_>| {
            name.chars > h.chars && name.keys.iter().any(|k| verified.contains(k))
        };
        // The byte end of `name` read in any case at `at`, where it fits.
        let reads = |at: usize, name: &str| {
            ci_len(&text[at..], name)
                .map(|len| at + len)
                .filter(|&end| fits(end, name))
        };
        let keys = |name: &Name<'_>| name.keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let mut links = LinkEnds::default();
        let mut found = Vec::new();
        let mut i = 0;
        while i < text.len() {
            let protected = protected_end(text, i, &mut links);
            if protected > i {
                i = protected;
                continue;
            }
            if !mention_start(text, i) {
                i += text[i..].chars().next().map_or(1, char::len_utf8);
                continue;
            }
            let at = i + 1;
            let mut mention = |read, outranked| {
                found.push(Mention {
                    start: i,
                    read,
                    outranked,
                })
            };
            // A qualified span names its signed key, so its name may differ in case.
            let names_here = || self.starting(&self.names, &self.names_by_first, &text[at..]);
            let qualified = names_here().find_map(|name| {
                let end = ci_len(&text[at..], name.text).map(|len| at + len)?;
                let hex = qualifier(&text[end..])?;
                name.keys.contains(hex.as_str()).then_some((hex, end))
            });
            if let Some((hex, end)) = qualified {
                mention(Read::Tag(hex), Vec::new());
                i = end + QUALIFIER_LEN;
                continue;
            }
            let named = names_here().find(|name| {
                text[at..].starts_with(name.text) && fits(at + name.text.len(), name.text)
            });
            // A verified handle that ends cleanly, in any case, outranks a
            // namesake's other name; only a longer verified name outranks it.
            let handle = handles_here(at)
                .filter_map(|h| Some((h, reads(at, h.text)?)))
                .max_by_key(|(h, _)| h.chars);
            let longer = handle.and_then(|(h, _)| {
                names_here().find_map(|name| {
                    Some((name, reads(at, name.text).filter(|_| outranks(name, h))?))
                })
            });
            let lost = |h: &Name<'_>| {
                h.keys
                    .iter()
                    .filter(|k| verified.contains(*k))
                    .map(|k| k.to_string())
                    .collect::<Vec<_>>()
            };
            let (end, read, outranked) = match (longer, handle) {
                // The longest exact-case name that itself outranks the handle.
                (Some((_, longer_end)), Some((h, _))) => match names_here().find(|name| {
                    outranks(name, h)
                        && text[at..].starts_with(name.text)
                        && fits(at + name.text.len(), name.text)
                }) {
                    Some(name) => {
                        // Only the name's verified holders outrank the handle.
                        let holders = name.keys.iter().filter(|k| verified.contains(*k));
                        (
                            at + name.text.len(),
                            binding(holders.map(|k| k.to_string()).collect()),
                            lost(h),
                        )
                    }
                    _ => (longer_end, Read::Literal { qualifier: None }, lost(h)),
                },
                (None, Some((h, end))) => (end, binding(keys(h)), Vec::new()),
                _ => match named {
                    Some(name) => {
                        // A longer self-asserted name can still swallow a verified one.
                        let unverified = !name.keys.iter().any(|k| verified.contains(k));
                        let shorter = names_here().find(|short| {
                            unverified
                                && short.chars <= name.chars
                                && short.keys.iter().any(|k| verified.contains(k))
                                && reads(at, short.text).is_some()
                        });
                        (
                            at + name.text.len(),
                            binding(keys(name)),
                            shorter.map_or_else(Vec::new, lost),
                        )
                    }
                    None => {
                        mention(Read::Unknown, Vec::new());
                        i += 1;
                        continue;
                    }
                },
            };
            // A qualifier no signed key with this name carries stays literal.
            if let Some(hex) = qualifier(&text[end..]) {
                mention(
                    Read::Literal {
                        qualifier: Some(hex),
                    },
                    outranked,
                );
                i = end + QUALIFIER_LEN;
                continue;
            }
            mention(read, outranked);
            i = end;
        }
        found
    }
}

fn binding(mut keys: Vec<String>) -> Read {
    if keys.len() == 1 {
        Read::Tag(keys.remove(0))
    } else {
        Read::Shared(keys)
    }
}

/// `text` with its markdown code blanked, so a `nostr:` link found in what's
/// left renders as a link. Unlike the mask for name mentions, this follows
/// markdown: an indented line is code only after a blank line and outside a
/// list, and a backtick span only once it closes in its paragraph.
pub(super) fn without_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut fence, mut blank_before, mut in_list, mut indented) = (None, true, false, false);
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let spaces = body.len() - body.trim_start_matches(' ').len();
        let tail = &body[spaces..];
        if let Some((c, len)) = fence {
            let run = tail.len() - tail.trim_start_matches(c).len();
            if spaces <= 3 && run >= len && tail[run..].trim().is_empty() {
                fence = None;
            }
            out.push('\n');
            continue;
        }
        if body.trim().is_empty() {
            blank_before = true;
            out.push('\n');
            continue;
        }
        let code_indent = spaces >= 4 || (spaces <= 3 && tail.starts_with('\t'));
        if code_indent && (indented || blank_before && !in_list) {
            indented = true;
            out.push('\n');
            continue;
        }
        indented = false;
        let marker = tail.trim_start_matches(|c: char| c.is_ascii_digit());
        let list_item = tail.starts_with(['-', '*', '+']) && tail[1..].starts_with([' ', '\t'])
            || marker.len() < tail.len()
                && marker.starts_with(['.', ')'])
                && marker[1..].starts_with([' ', '\t']);
        in_list = list_item || in_list && (code_indent || spaces > 0 || !blank_before);
        blank_before = false;
        let fence_char = tail.chars().next().filter(|c| matches!(c, '`' | '~'));
        if let (true, Some(c)) = (spaces <= 3, fence_char) {
            let len = tail.len() - tail.trim_start_matches(c).len();
            if len >= 3 {
                fence = Some((c, len));
                out.push('\n');
                continue;
            }
        }
        out.push_str(line);
    }
    blank_closed_spans(&out)
}

/// `text` with each backtick code span blanked to a space once a run of the
/// same length closes it within its paragraph.
fn blank_closed_spans(text: &str) -> String {
    let ticks = |s: &str| s.len() - s.trim_start_matches('`').len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(n) = text[i..].find('`') {
        let start = i + n;
        let run = ticks(&text[start..]);
        let after = start + run;
        let paragraph = text[after..].find("\n\n").map_or(text.len(), |n| after + n);
        let mut close = None;
        let mut j = after;
        while let Some(m) = text[j..paragraph].find('`') {
            let len = ticks(&text[j + m..paragraph]);
            if len == run {
                close = Some(j + m + len);
                break;
            }
            j += m + len;
        }
        out.push_str(&text[i..start]);
        match close {
            Some(end) => {
                out.push(' ');
                i = end;
            }
            None => {
                out.push_str(&text[start..after]);
                i = after;
            }
        }
    }
    out.push_str(&text[i..]);
    out
}

/// The offset of every `@` the renderer could read as a mention: outside
/// code, links and URLs, and not after a word character, `@`, `/` or `\\`.
pub(super) fn mention_starts(text: &str) -> Vec<usize> {
    read_mentions(text, &[]).iter().map(|m| m.start).collect()
}

/// The bytes of `text` that spell `name` from its start in any case,
/// folding each character on both sides.
pub(super) fn ci_len(text: &str, name: &str) -> Option<usize> {
    let mut chars = text.char_indices();
    for n in name.chars() {
        let (_, t) = chars.next()?;
        if !t.to_lowercase().eq(n.to_lowercase()) {
            return None;
        }
    }
    Some(chars.next().map_or(text.len(), |(at, _)| at))
}

/// Whether a name ends cleanly before `rest`: not before a word character,
/// and for a username not before a hyphen or `.word` either.
pub(super) fn ends_cleanly(rest: &str, username: bool) -> bool {
    let mut chars = rest.chars();
    let next = chars.next();
    let continues = match next {
        Some('-') => true,
        Some('.') => chars.next().is_some_and(|c| word(c) || c == '-'),
        _ => false,
    };
    !next.is_some_and(word) && !(continues && username)
}

fn mention_start(text: &str, i: usize) -> bool {
    let before = text[..i].chars().next_back();
    text[i..].starts_with('@') && !before.is_some_and(|c| word(c) || matches!(c, '@' | '/' | '\\'))
}

/// `\p{L}\p{N}_`.
pub(super) fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// ` (` + 64 hex + `)`.
const QUALIFIER_LEN: usize = 2 + 64 + 1;

/// Whether `text` holds a ` (<64 hex>)` namesake qualifier anywhere.
pub(super) fn has_qualifier(text: &str) -> bool {
    text.match_indices(" (")
        .any(|(at, _)| qualifier(&text[at..]).is_some())
}

/// The lowercase pubkey of a leading ` (<64 hex>)` namesake qualifier.
fn qualifier(rest: &str) -> Option<String> {
    let hex = rest.strip_prefix(" (")?.get(..64)?;
    (hex.bytes().all(|b| b.is_ascii_hexdigit()) && rest[2 + 64..].starts_with(')'))
        .then(|| hex.to_ascii_lowercase())
}

/// The end of code, a link or a URL starting at `start`, or `start` itself.
fn protected_end(text: &str, start: usize, links: &mut LinkEnds) -> usize {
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
        if let Some(end) = links.end(text, start) {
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

/// The end of the inline or reference link at an index (`[label](dest)` or
/// `[label][ref]`, also after `!`). A label ends at the first `]` on its line
/// and a destination at the first `)`. Each search keeps its last answer,
/// which also holds for a later index before that answer, so one scan of a
/// text in order stays linear in its length, also through a run of `[`.
#[derive(Default)]
struct LinkEnds {
    label: Search,
    reference: Search,
    destination: Search,
}

struct Search {
    from: usize,
    found: usize,
}

impl Default for Search {
    fn default() -> Self {
        Search {
            from: usize::MAX,
            found: 0,
        }
    }
}

impl Search {
    /// The first `stop` or newline at or after `index`, else the text's end.
    fn next(&mut self, text: &str, index: usize, stop: char) -> usize {
        if index < self.from || index > self.found {
            self.found = text
                .get(index..)
                .and_then(|rest| rest.find([stop, '\n']))
                .map_or(text.len(), |n| index + n);
            self.from = index;
        }
        self.found
    }
}

impl LinkEnds {
    fn end(&mut self, text: &str, start: usize) -> Option<usize> {
        let opening = if text[start..].starts_with('!') { 2 } else { 1 };
        let label = self.label.next(text, start + opening, ']');
        if !text[label..].starts_with(']') {
            return None;
        }
        let after = &text[label + 1..];
        let (search, stop) = if after.starts_with('(') {
            (&mut self.destination, ')')
        } else if after.starts_with('[') {
            (&mut self.reference, ']')
        } else {
            return None;
        };
        let end = search.next(text, label + 2, stop);
        text[end..].starts_with(stop).then_some(end + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::{mention_starts, read_mentions, Person, Read};

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn ada() -> Person<'static> {
        Person {
            pubkey: A,
            names: vec!["Ada Quill", "aquill"],
            handle: Some("aquill"),
            verified: true,
        }
    }

    fn tags(text: &str, people: &[Person<'_>]) -> Vec<String> {
        let mut tagged: Vec<String> = read_mentions(text, people)
            .into_iter()
            .filter_map(|m| match m.read {
                Read::Tag(pubkey) => Some(pubkey),
                _ => None,
            })
            .collect();
        tagged.sort();
        tagged.dedup();
        tagged
    }

    #[test]
    fn verified_names_tag_and_other_text_does_not() {
        for text in [
            "hi @Ada Quill!",
            "hi @aquill",
            "hi @AQUILL.",
            "(@aquill)",
            "```\ncode\n```\n@aquill",
            "[a]\n@aquill",
        ] {
            assert_eq!(tags(text, &[ada()]), vec![A], "{text}");
        }
        for text in [
            "hi @Ada",
            "hi @ada quill",
            "a@aquill",
            "/@aquill",
            "\\@aquill",
            "@aquill-bot",
            "@aquill.dev",
            "`@aquill`",
            "[@aquill](https://x.test)",
            "[@aquill][ref]",
            "https://x.test/@aquill",
            "    @aquill",
            "```\n@aquill\n```",
            "```\n@aquill\n    ```\n@aquill",
        ] {
            assert!(tags(text, &[ada()]).is_empty(), "{text}");
        }
    }

    #[test]
    fn mention_starts_skip_code_links_and_words() {
        assert_eq!(mention_starts("(@a) b@c `@d` @e NOSTR:@f"), vec![1, 14]);
    }

    #[test]
    fn case_folds_per_character_outside_ascii() {
        let people = [Person {
            pubkey: A,
            names: vec!["Émile Ñuñez", "émile"],
            handle: Some("émile"),
            verified: true,
        }];
        assert_eq!(tags("@ÉMILE!", &people), vec![A]);
        assert_eq!(tags("@Émile Ñuñez", &people), vec![A]);
        assert_eq!(
            read_mentions("@ÉMILE ÑUÑEZ", &people)[0].read,
            Read::Literal { qualifier: None }
        );
        // Folding `İ` changes its byte length; it must not shift the span.
        assert!(tags("@İmile", &people).is_empty());
    }

    #[test]
    fn namesakes_tag_only_with_a_known_pubkey_qualifier() {
        let sam = |pubkey| Person {
            pubkey,
            names: vec!["Sam"],
            handle: None,
            verified: false,
        };
        let people = [sam(A), sam(B)];
        assert_eq!(
            read_mentions("@Sam", &people)[0].read,
            Read::Shared(vec![A.into(), B.into()])
        );
        assert_eq!(
            tags(&format!("@sam ({})", B.to_uppercase()), &people),
            vec![B]
        );
        let stranger = "c".repeat(64);
        let text = format!("@Sam ({stranger}) @Sam ({A})");
        let read = read_mentions(&text, &people);
        assert_eq!(
            read[0].read,
            Read::Literal {
                qualifier: Some(stranger)
            }
        );
        // The literal qualifier is skipped, not rescanned.
        assert_eq!(read.len(), 2);
        assert_eq!(read[1].read, Read::Tag(A.into()));
    }

    #[test]
    fn a_handle_outranks_longer_unverified_names_but_not_verified_ones() {
        let namesake = |verified| Person {
            pubkey: B,
            names: vec!["aquill", "aquill jr"],
            handle: None,
            verified,
        };
        let people = [ada(), namesake(false)];
        for text in ["@aquill", "@aquill jr", "@AQUILL JR"] {
            assert_eq!(tags(text, &people), vec![A], "{text}");
        }
        let people = [ada(), namesake(true)];
        let longer = read_mentions("@aquill jr", &people);
        assert_eq!(longer[0].read, Read::Tag(B.into()));
        assert_eq!(longer[0].outranked, [A]);
        let literal = read_mentions("@AQUILL JR", &people);
        assert_eq!(literal[0].read, Read::Literal { qualifier: None });
        assert_eq!(literal[0].outranked, [A]);
    }

    #[test]
    fn a_longer_verified_name_outranks_a_handle_beside_a_longer_unverified_one() {
        let person = |pubkey, names, handle, verified| Person {
            pubkey,
            names,
            handle,
            verified,
        };
        let c = "c".repeat(64);
        for captor in ["Asmith Jones please", "Asmith Jones,"] {
            let people = [
                person(A, vec!["Ada Smith", "asmith"], Some("asmith"), true),
                person(B, vec!["Asmith Jones"], Some("ajones"), true),
                person(&c, vec![captor], None, false),
            ];
            for text in ["@Asmith Jones please review", "@Asmith Jones, hi"] {
                let read = read_mentions(text, &people);
                assert_eq!(read[0].read, Read::Tag(B.into()), "{captor}: {text}");
                assert_eq!(read[0].outranked, [A], "{captor}: {text}");
            }
        }
    }

    #[test]
    fn a_longer_unverified_name_outranks_every_verified_holder() {
        let c = "c".repeat(64);
        let quill = |pubkey| Person {
            pubkey,
            names: vec!["Ada Quill"],
            handle: None,
            verified: true,
        };
        let people = [
            quill(A),
            quill(B),
            Person {
                pubkey: &c,
                names: vec!["Ada Quill,"],
                handle: None,
                verified: false,
            },
        ];
        let read = read_mentions("hi @Ada Quill, there", &people);
        assert_eq!(read[0].read, Read::Tag(c.clone()));
        assert_eq!(read[0].outranked, [A, B]);
        // The same name in another case is outranked too.
        let people = [
            quill(A),
            Person {
                pubkey: &c,
                names: vec!["ada quill"],
                handle: None,
                verified: false,
            },
        ];
        assert_eq!(read_mentions("@ada quill", &people)[0].outranked, [A]);
    }

    #[test]
    fn a_run_of_brackets_stays_linear() {
        let text = format!("{}@aquill", "[".repeat(200_000));
        assert_eq!(tags(&text, &[ada()]), vec![A]);
    }
}
