mod edit;
mod group_mentions;
mod mention_render;

use buzz_sdk::{DeleteMessageOptions, DiffMeta, ThreadRef, VoteDirection};
use nostr::PublicKey;
use uuid::Uuid;

use crate::client::{normalize_events, normalize_write_response, BuzzClient};
use crate::commands::event_output::{format_events, thread_markers};
use crate::commands::sent_from_thread;
use crate::error::CliError;
use crate::validate::{
    infer_language, parse_event_id, parse_uuid, read_or_stdin, truncate_diff,
    validate_content_size, validate_hex64, validate_uuid, MAX_DIFF_BYTES,
};
use std::collections::{HashMap, HashSet};

use super::verified_profiles::{
    discover_authority, fetch_verified_profiles, verified_profiles_from_events, Authority,
    VerifiedProfile, READS_IN_FLIGHT,
};
use buzz_sdk::mentions::{extract_nostr_uris, MENTION_CAP};
use futures_util::{StreamExt, TryStreamExt};
use mention_render::Read;

/// Extract the thread root event ID from a Nostr tag array.
///
/// Delegates marker parsing and collapse to [`buzz_core::nip10`] (shared with
/// relay ingest and ACP) so id-validity, marker selection, and top-level
/// classification cannot drift:
/// - A `root`+`reply` parent returns its root event ID.
/// - A `reply`-only parent returns the reply target (a direct reply's parent IS
///   the root).
/// - A root-only or marker-less parent returns `None` (it is top-level and its
///   own root).
fn find_root_from_tags(tags: &serde_json::Value) -> Option<String> {
    thread_markers(tags).resolve().map(|(root, _)| root)
}

fn thread_ref_from_parent_tags(
    parent_eid: nostr::EventId,
    parent_event_id: &str,
    tags: &serde_json::Value,
) -> Result<ThreadRef, CliError> {
    let root_eid = match find_root_from_tags(tags) {
        Some(root_hex) if root_hex != parent_event_id => parse_event_id(&root_hex)?,
        _ => parent_eid,
    };

    Ok(ThreadRef {
        root_event_id: root_eid,
        parent_event_id: parent_eid,
    })
}

/// Build a `ThreadRef` for a reply, given the immediate parent's event ID.
///
/// Fetches the parent event from the relay and inspects its NIP-10 `e` tags to
/// determine the thread root:
/// - Direct reply (parent is top-level): `root == parent`.
/// - Nested reply: `root` is the parent's own root marker; `parent` is unchanged.
///
/// Ensures CLI-sent replies thread correctly using the same NIP-10 logic.
pub(super) async fn fetch_event(
    client: &BuzzClient,
    event_id: &str,
) -> Result<serde_json::Value, CliError> {
    let filter = serde_json::json!({ "ids": [event_id], "limit": 1 });
    let raw = client.query(&filter).await?;
    let events: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| CliError::Other(format!("failed to parse query response: {e}")))?;
    events
        .as_array()
        .and_then(|events| events.first())
        .cloned()
        .ok_or_else(|| CliError::NotFound(format!("event {event_id} not found")))
}

async fn resolve_thread_ref(
    client: &BuzzClient,
    parent_event_id: &str,
) -> Result<ThreadRef, CliError> {
    let event = fetch_event(client, parent_event_id).await?;
    thread_ref_from_event(parent_event_id, &event)
}

fn thread_ref_from_event(event_id: &str, event: &serde_json::Value) -> Result<ThreadRef, CliError> {
    let parent_eid = parse_event_id(event_id)?;
    let tags = event
        .get("tags")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    thread_ref_from_parent_tags(parent_eid, event_id, &tags)
}

/// Resolve the channel UUID for an event by querying for it via POST /query.
/// Extracts the `h` tag value from the returned event's tags.
pub(super) fn channel_id_from_event(
    event_id: &str,
    event: &serde_json::Value,
) -> Result<Uuid, CliError> {
    let tags = event
        .get("tags")
        .and_then(|tags| tags.as_array())
        .ok_or_else(|| CliError::Other("event missing 'tags' field".into()))?;
    tags.iter()
        .filter_map(|tag| tag.as_array())
        .find(|tag| tag.first().and_then(|value| value.as_str()) == Some("h"))
        .and_then(|tag| tag.get(1))
        .and_then(|value| value.as_str())
        .ok_or_else(|| {
            CliError::Other(format!(
                "event {event_id} has no h-tag — cannot determine channel"
            ))
        })
        .and_then(|channel_id| {
            Uuid::parse_str(channel_id).map_err(|_| {
                CliError::Other(format!("event h-tag is not a valid UUID: {channel_id}"))
            })
        })
}

async fn resolve_channel_id(client: &BuzzClient, event_id: &str) -> Result<Uuid, CliError> {
    let event = fetch_event(client, event_id).await?;
    channel_id_from_event(event_id, &event)
}

/// A channel member's names, as `messages send` resolves them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Member {
    pubkey: String,
    /// Their newest kind:0's clean `display_name`, else `name`.
    kind0_name: Option<String>,
    /// The name the desktop shows a member by when it differs from their
    /// verified display name: an unverified member's kind:0 name, and either
    /// one with a 10-hex pubkey suffix when another verified member shows by
    /// it or, for a verified member, shares their username.
    shown_name: Option<String>,
    verified: Option<VerifiedProfile>,
}

impl Member {
    /// The names the desktop renders this member's tag by: a verified
    /// person's verified names and suffixed name, else their kind:0 name. A
    /// verified member's kind:0 name is self-asserted, so it names no one.
    fn rendered_names(&self) -> Vec<&str> {
        match &self.verified {
            Some(v) => [
                Some(&v.display_name),
                v.full_name.as_ref(),
                Some(&v.username),
                self.shown_name.as_ref(),
            ]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect(),
            None => self.shown_name.iter().map(String::as_str).collect(),
        }
    }

    /// Whether this member's tag is meant to read over a shorter verified
    /// name: theirs is verified, or the desktop qualifies it as a namesake.
    fn reads_over_verified(&self) -> bool {
        self.verified.is_some() || self.shown_name != self.kind0_name
    }

    fn person(&self) -> mention_render::Person<'_> {
        mention_render::Person {
            pubkey: &self.pubkey,
            names: self.rendered_names(),
            handle: self.verified.as_ref().map(|v| v.username.as_str()),
            verified: self.verified.is_some(),
        }
    }

    /// What to write so the desktop renders this member's tag among
    /// `members`: their verified username or shown name, else that name
    /// with their pubkey qualifier, else a `nostr:` URI.
    fn tagging_name(&self, index: &mention_render::Index<'_>) -> String {
        let tags = |text: &str| {
            index.read(text).first().is_some_and(|m| {
                m.read == Read::Tag(self.pubkey.clone())
                    && (m.outranked.is_empty() || self.reads_over_verified())
            })
        };
        let name = match &self.verified {
            Some(v) => Some(v.username.as_str()),
            None => self.shown_name.as_deref(),
        };
        name.into_iter()
            .flat_map(|name| [format!("@{name}"), format!("@{name} ({})", self.pubkey)])
            .find(|text| tags(text))
            .unwrap_or_else(|| {
                PublicKey::from_hex(&self.pubkey)
                    .ok()
                    .and_then(|pk| nostr::ToBech32::to_bech32(&pk).ok())
                    .map_or_else(|| self.pubkey.clone(), |npub| format!("nostr:{npub}"))
            })
    }
}

/// What a message's mention text tags among the channel's members.
#[derive(Debug, Default)]
struct ContentTags {
    /// Each `@` that shows as a member's tag, with that member's pubkey.
    tags: Vec<(usize, String)>,
    /// Each `@word` that names no one, or several people, without its `@`.
    guessed: Vec<String>,
}

/// The members a message's `@name`s tag, read with the desktop renderer's
/// rules over every member. Refuses mention text that would show as plain
/// text where it names a member, a qualifier for a non-member, and a
/// verified username that loses its tag to a longer name; each error says
/// what to write. Without explicit recipients, an `@word` that names no one or
/// several people is refused too.
fn content_tags(
    content: &str,
    members: &[Member],
    has_explicit_mentions: bool,
) -> Result<ContentTags, CliError> {
    let people: Vec<_> = members.iter().map(Member::person).collect();
    let index = mention_render::Index::new(&people);
    let member = |pubkey: &str| members.iter().find(|m| m.pubkey == pubkey);
    let mut found = ContentTags::default();
    let mut fixes: Vec<String> = Vec::new();
    let hints = std::cell::OnceCell::new();
    for mention in index.read(content) {
        let at = mention.start + 1;
        let hidden = content[at..].len() - attempt(&content[at..]).len();
        let written = &content[mention.start..at + hidden + written_len(&content[at + hidden..])];
        let owners: Vec<&Member> = mention.outranked.iter().filter_map(|p| member(p)).collect();
        let meant = match &mention.read {
            Read::Tag(pk) => member(pk).is_some_and(Member::reads_over_verified),
            Read::Shared(pubkeys) => {
                has_explicit_mentions
                    && pubkeys
                        .iter()
                        .all(|pk| member(pk).is_some_and(Member::reads_over_verified))
            }
            _ => false,
        };
        match mention.read {
            _ if !owners.is_empty() && !meant => fixes.push(format!("{}{}", match owners.as_slice() {
                [owner] => {
                    let name = owner.verified.as_ref().map_or("", |v| v.display_name.as_str());
                    format!(
                        "'{written}' would not show as {name}'s tag; write @{name} ({})",
                        owner.pubkey
                    )
                }
                _ => format!(
                    "'{written}' would not show as a verified member's tag; write one of {}",
                    owners
                        .iter()
                        .map(|m| m.tagging_name(&index))
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
            }, match &mention.read {
                Read::Tag(pk) => member(pk).into_iter().collect(),
                Read::Shared(pubkeys) => pubkeys.iter().filter_map(|p| member(p)).collect(),
                Read::Literal { qualifier: Some(hex) } => member(hex).into_iter().collect(),
                Read::Literal { .. } | Read::Unknown => suggestions(content, at, hints.get_or_init(|| Hints::new(members))).0,
            }
            .into_iter()
            .filter(|m| !owners.contains(m))
            .map(|m| {
                let name = m.verified.as_ref().map(|v| v.display_name.as_str());
                let name = name.or(m.shown_name.as_deref()).unwrap_or(&m.pubkey);
                format!("; to tag {name}, write {}", m.tagging_name(&index))
            })
            .collect::<String>())),
            Read::Tag(pubkey) => found.tags.push((mention.start, pubkey)),
            Read::Shared(_) if has_explicit_mentions => found.guessed.push(written[1..].to_owned()),
            Read::Shared(pubkeys) => fixes.push(format!(
                "'{written}' names several members; write one of {}",
                pubkeys
                    .iter()
                    .filter_map(|p| member(p))
                    .map(|m| m.tagging_name(&index))
                    .collect::<Vec<_>>()
                    .join(", "),
            )),
            Read::Literal {
                qualifier: Some(hex),
            } if member(&hex).is_none() => fixes.push(format!(
                "'{written} ({hex})' names a pubkey that is not a channel member"
            )),
            // A qualifier names its member outright.
            Read::Literal {
                qualifier: Some(hex),
            } => fixes.extend(member(&hex).map(|m| {
                format!("'{written}' would not show as a tag; write {}", m.tagging_name(&index))
            })),
            Read::Literal { .. } | Read::Unknown => match suggestions(content, at, hints.get_or_init(|| Hints::new(members))) {
                // Hidden characters after the `@` still make an attempted mention.
                (named, _) if named.is_empty() && !attempt(&content[at..]).starts_with(mention_render::word) => {}
                // A self-asserted name never outweighs the recipients given.
                (_, false) if has_explicit_mentions => {
                    let word = attempt(&content[at..]);
                    found.guessed.push(word[..written_len(word)].to_owned())
                }
                (named, _) if named.is_empty() => fixes.push(match continued_username(&content[at..], members) {
                    Some((username, len)) => format!(
                        "'@{}' continues the username @{username}, so it would not show as a tag; end the username there, or write nostr:npub… for anyone else",
                        &content[at..at + len]
                    ),
                    None => format!(
                    "mention '{written}' does not match a current channel member; write the person's @username, or nostr:npub… for anyone else"
                    ),
                }),
                (named, _) => fixes.push(format!(
                    "'{written}' would not show as a tag; write {}{}",
                    if named.len() > 1 { "one of " } else { "" },
                    named
                        .iter()
                        .map(|m| m.tagging_name(&index))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            },
        }
    }
    refuse(fixes).map(|()| found)
}

/// Every member's names bucketed by first folded character, and the folded
/// verified usernames, built once per send for the refusal hints.
struct Hints<'m> {
    names_by_first: HashMap<char, Vec<(&'m Member, &'m str, bool)>>,
    usernames: HashSet<String>,
}

/// `text` lowercased character by character, as `ci_len` compares it.
fn fold(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

impl<'m> Hints<'m> {
    fn new(members: &'m [Member]) -> Self {
        let mut names_by_first: HashMap<char, Vec<_>> = HashMap::new();
        for m in members {
            let verified = m.verified.is_some();
            let names = m.rendered_names().into_iter().map(|name| (name, verified));
            for (name, verified) in names.chain(m.kind0_name.as_deref().map(|name| (name, false))) {
                if let Some(first) = mention_render::first_folded(name) {
                    names_by_first
                        .entry(first)
                        .or_default()
                        .push((m, name, verified));
                }
            }
        }
        let usernames = members
            .iter()
            .filter_map(|m| Some(fold(&m.verified.as_ref()?.username)))
            .collect();
        Self {
            names_by_first,
            usernames,
        }
    }
}

/// The members whose names read in any case at `at` up to a word boundary,
/// and whether a verified name reads there: every holder of the longest
/// verified name, then every holder of the longest name of any kind. A
/// verified member's kind:0 name is self-asserted, so it counts only where
/// no verified name reads.
fn suggestions<'m>(content: &str, at: usize, hints: &Hints<'m>) -> (Vec<&'m Member>, bool) {
    let bucket = mention_render::first_folded(&content[at..])
        .and_then(|first| hints.names_by_first.get(&first))
        .map_or(&[][..], Vec::as_slice);
    let mut reads: Vec<(&Member, usize, bool)> = bucket
        .iter()
        .filter_map(|&(m, name, verified)| {
            let end = at + mention_render::ci_len(&content[at..], name)?;
            let username = hints.usernames.contains(&fold(name));
            mention_render::ends_cleanly(&content[end..], username)
                .then(|| (m, name.chars().count(), verified))
        })
        .collect();
    let any_verified = reads.iter().any(|(_, _, verified)| *verified);
    if any_verified {
        reads.retain(|(m, _, verified)| *verified || m.verified.is_none());
    }
    let longest = |verified_only: bool| {
        let tier = reads
            .iter()
            .filter(move |(_, _, verified)| *verified || !verified_only);
        let most = tier.clone().map(|(_, chars, _)| *chars).max();
        tier.filter(move |(_, chars, _)| Some(*chars) == most)
            .map(|(m, _, _)| *m)
    };
    let mut found: Vec<&Member> = Vec::new();
    for m in longest(true).chain(longest(false)) {
        if !found.iter().any(|f| f.pubkey == m.pubkey) {
            found.push(m);
        }
    }
    (found, any_verified)
}

/// A member's verified username that `rest` starts with and continues past
/// with `-` or `.word`, and the length of the whole continued text.
fn continued_username<'m>(rest: &str, members: &'m [Member]) -> Option<(&'m str, usize)> {
    let username = members.iter().find_map(|m| {
        let username = m.verified.as_ref()?.username.as_str();
        let end = mention_render::ci_len(rest, username)?;
        (!mention_render::ends_cleanly(&rest[end..], true)
            && mention_render::ends_cleanly(&rest[end..], false))
        .then_some(username)
    })?;
    let len = rest
        .find(|c: char| !(mention_render::word(c) || matches!(c, '-' | '.')))
        .unwrap_or(rest.len());
    Some((username, rest[..len].trim_end_matches('.').len()))
}

/// `rest` without leading default-ignorable characters.
fn attempt(rest: &str) -> &str {
    rest.trim_start_matches(ignorable)
}

/// The first word's length, for quoting what was written.
fn written_len(rest: &str) -> usize {
    rest.find(|c: char| !mention_render::word(c))
        .unwrap_or(rest.len())
}

/// Refuse a message whose tags the desktop would not show as written: an
/// `@name` picked for a member that doesn't show as their tag among the
/// tagged people, or an explicit recipient with no tag in the text beside
/// a guessed `@word` that starts one of their names, in any case.
fn check_rendered_tags(
    content: &str,
    members: &[Member],
    mentions: &[String],
    found: &ContentTags,
    explicit: &[String],
    uri_pubkeys: &[String],
) -> Result<(), CliError> {
    let tagged: Vec<&Member> = members
        .iter()
        .filter(|m| mentions.contains(&m.pubkey))
        .collect();
    let people: Vec<_> = tagged.iter().map(|m| m.person()).collect();
    let shown = mention_render::read_mentions(content, &people);
    let shows = |start: Option<usize>, pubkey: &str| {
        shown
            .iter()
            .any(|m| start.is_none_or(|s| m.start == s) && m.read == Read::Tag(pubkey.to_owned()))
    };
    let everyone: Vec<_> = members.iter().map(Member::person).collect();
    let index = mention_render::Index::new(&everyone);
    let member = |pubkey: &str| members.iter().find(|m| m.pubkey == pubkey);
    let mut fixes = Vec::new();
    for (start, pubkey) in &found.tags {
        if let (false, Some(m)) = (shows(Some(*start), pubkey), member(pubkey)) {
            let at = start + 1;
            fixes.push(format!(
                "'{}' would not show as a tag; write {}",
                &content[*start..at + written_len(&content[at..])],
                m.tagging_name(&index)
            ));
        }
    }
    let could_name = |m: &&Member| {
        let names = m
            .rendered_names()
            .into_iter()
            .chain(m.kind0_name.as_deref());
        names
            .flat_map(|n| {
                found
                    .guessed
                    .iter()
                    .filter(|w| !w.is_empty())
                    .map(move |w| (n, w))
            })
            .any(|(name, word)| mention_render::ci_len(name, word).is_some())
    };
    for pubkey in explicit {
        if let (false, false, Some(m)) = (
            shows(None, pubkey),
            uri_pubkeys.contains(pubkey),
            member(pubkey).filter(could_name),
        ) {
            fixes.push(format!(
                "--mention {pubkey} has no tag in the text; to tag them write {}",
                m.tagging_name(&index)
            ));
        }
    }
    refuse(fixes)
}

fn refuse(mut fixes: Vec<String>) -> Result<(), CliError> {
    if fixes.is_empty() {
        return Ok(());
    }
    fixes.dedup();
    Err(CliError::Usage(format!(
        "mention text would not show as tags: {}",
        fixes.join("; ")
    )))
}

/// Channel members, with their names when the message has mention text.
#[derive(Default)]
struct ContentMentions {
    member_pubkeys: Vec<String>,
    members: Vec<Member>,
    /// The relay's verified-profile authority, read once per send.
    authority: Option<Authority>,
    /// Only the members profile search found, so a refusal reloads them all.
    searched: bool,
}

/// kind:0 authors per query.
const PROFILES_PER_QUERY: usize = 128;

/// Most profile searches a send makes before loading every member instead.
const MAX_SEARCH_QUERIES: usize = 8;

/// Load the channel membership snapshot, plus each member's kind:0 name and
/// verified profile when the message has an `@` the renderer could read.
///
/// Lookup failures are fatal when mention processing is requested: publishing
/// visible mention text without its intended `p` tag is worse than not sending.
async fn resolve_content_mentions(
    client: &BuzzClient,
    channel_id: &str,
    content: &str,
    has_explicit_mentions: bool,
    search_for: Option<&[String]>,
) -> Result<ContentMentions, CliError> {
    let has_mention_text = !mention_render::mention_starts(content).is_empty();
    if !has_mention_text && !has_explicit_mentions {
        return Ok(ContentMentions::default());
    }

    let members_filter = serde_json::json!({
        "kinds": [39002],
        "#d": [channel_id],
        "limit": 1,
    });
    let member_pubkeys = fetch_member_pubkeys(client, &members_filter)
        .await
        .ok_or_else(|| {
            CliError::Other("could not load channel membership for mention preflight".into())
        })?;
    if !has_mention_text {
        return Ok(ContentMentions {
            member_pubkeys,
            ..ContentMentions::default()
        });
    }

    let authority = discover_authority(client).await?;
    let found = match search_for {
        Some(keys) => {
            searched_members(client, content, keys, &member_pubkeys, authority.as_ref()).await?
        }
        None => None,
    };
    let searched = found.is_some();
    let members = match found {
        Some(members) => members,
        None => all_members(client, &member_pubkeys, authority.as_ref()).await?,
    };
    Ok(ContentMentions {
        member_pubkeys,
        members,
        authority,
        searched,
    })
}

/// Every member with their kind:0 name and verified profile.
async fn all_members(
    client: &BuzzClient,
    member_pubkeys: &[String],
    authority: Option<&Authority>,
) -> Result<Vec<Member>, CliError> {
    let verified = async {
        match authority {
            Some(authority) => {
                fetch_verified_profiles(client, &authority.pubkey, member_pubkeys).await
            }
            None => Ok(HashMap::new()),
        }
    };
    let (profile_events, mut verified) =
        tokio::try_join!(fetch_kind0s(client, member_pubkeys), verified)?;
    Ok(members_from(member_pubkeys, &profile_events, &mut verified))
}

/// The kind:0 events of `pubkeys`, `PROFILES_PER_QUERY` authors per query.
async fn fetch_kind0s(
    client: &BuzzClient,
    pubkeys: &[String],
) -> Result<Vec<serde_json::Value>, CliError> {
    let pages: Vec<Vec<serde_json::Value>> =
        futures_util::stream::iter(pubkeys.chunks(PROFILES_PER_QUERY))
            .map(|chunk| async move {
                let filter = serde_json::json!({ "kinds": [0], "authors": chunk });
                fetch_events(client, &filter).await.ok_or_else(|| {
                    CliError::Other("could not load member profiles for mention resolution".into())
                })
            })
            .buffer_unordered(READS_IN_FLIGHT)
            .try_collect()
            .await?;
    Ok(pages.concat())
}

/// The members an `@` in `content` could name, found by profile search for
/// each `@`'s leading letters and digits, plus the members among `keys`.
/// `None` when a search can't find them all or costs more than loading
/// every member: no searchable verified profiles, an `@` that
/// `mention_queries` can't search, more searches and key pages than the
/// full load's pages (at most `MAX_SEARCH_QUERIES`), a full page, or an
/// `@` that doesn't read as a verified member's username.
async fn searched_members(
    client: &BuzzClient,
    content: &str,
    keys: &[String],
    member_pubkeys: &[String],
    authority: Option<&Authority>,
) -> Result<Option<Vec<Member>>, CliError> {
    let Some(authority) = authority.filter(|a| a.searchable) else {
        return Ok(None);
    };
    let limit = member_pubkeys
        .len()
        .div_ceil(PROFILES_PER_QUERY)
        .min(MAX_SEARCH_QUERIES);
    let Some(queries) = mention_queries(content, limit) else {
        return Ok(None);
    };
    let mut events = Vec::new();
    for query in &queries {
        let body = serde_json::json!({ "query": query, "limit": super::users::SEARCH_PAGE });
        let raw = client.post_json_authed("/profiles/search", &body).await?;
        let page: Vec<serde_json::Value> = serde_json::from_str(&raw)
            .map_err(|e| CliError::Other(format!("failed to parse response: {e}")))?;
        let people: HashSet<String> = page
            .iter()
            .filter_map(|e| match e.get("kind").and_then(|v| v.as_u64()) {
                Some(0) => e.get("pubkey")?.as_str().map(str::to_ascii_lowercase),
                Some(k) if k == u64::from(buzz_core::kind::KIND_VERIFIED_PROFILE) => {
                    Some(crate::client::extract_d_tag(e))
                }
                _ => None,
            })
            .collect();
        if people.len() >= super::users::SEARCH_PAGE {
            return Ok(None);
        }
        events.extend(page);
    }
    let mut verified = verified_profiles_from_events(&events, &authority.pubkey);
    let mut profile_events: Vec<serde_json::Value> = events
        .into_iter()
        .filter(|e| e.get("kind").and_then(|v| v.as_u64()) == Some(0))
        .collect();
    let found: HashSet<String> = profile_events
        .iter()
        .filter_map(|e| e.get("pubkey")?.as_str().map(str::to_ascii_lowercase))
        .chain(verified.keys().cloned())
        .collect();
    let wanted: Vec<String> = keys
        .iter()
        .filter(|pk| !found.contains(*pk) && member_pubkeys.contains(pk))
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if queries.len() + wanted.len().div_ceil(PROFILES_PER_QUERY) > limit {
        return Ok(None);
    }
    if !wanted.is_empty() {
        let (profiles, more) = tokio::try_join!(
            fetch_kind0s(client, &wanted),
            fetch_verified_profiles(client, &authority.pubkey, &wanted),
        )?;
        profile_events.extend(profiles);
        verified.extend(more);
    }
    let candidates: Vec<String> = member_pubkeys
        .iter()
        .filter(|pk| found.contains(*pk) || wanted.contains(pk))
        .cloned()
        .collect();
    let members = members_from(&candidates, &profile_events, &mut verified);
    // Search can miss an unverified kind:0 name that outranks a verified
    // display name, but none outranks a verified username.
    let people: Vec<_> = members.iter().map(Member::person).collect();
    let complete = mention_render::Index::new(&people)
        .read(content)
        .iter()
        .all(|mention| {
            let Read::Tag(pubkey) = &mention.read else {
                return false;
            };
            let rest = &content[mention.start + 1..];
            members
                .iter()
                .filter(|m| &m.pubkey == pubkey)
                .filter_map(|m| m.verified.as_ref())
                .filter_map(|v| mention_render::ci_len(rest, &v.username))
                .any(|end| mention_render::ends_cleanly(&rest[end..], true))
        });
    Ok(complete.then_some(members))
}

/// The lowercased leading letters and digits after each `@` the renderer
/// could read, once each, or `None` when there are more than `limit` or one
/// can't be searched completely: profile search skips verified names under
/// 3 characters, a hidden character after the `@` has none, and the relay
/// may split or fold a non-ASCII word differently. A bare `@` reads as
/// plain text, and a ` (<pubkey>)` qualifier can name a member the search
/// missed, so neither can be vouched for.
fn mention_queries(content: &str, limit: usize) -> Option<Vec<String>> {
    if mention_render::has_qualifier(content) {
        return None;
    }
    let mut queries = Vec::new();
    let mut seen = HashSet::new();
    for start in mention_render::mention_starts(content) {
        let rest = &content[start + 1..];
        let run: String = rest.chars().take_while(|c| c.is_alphanumeric()).collect();
        // The relay limits the lowercased query, which can be longer.
        let query = run.to_lowercase();
        let len = query.chars().count();
        if !query.is_ascii() || !(3..=super::users::PROFILE_SEARCH_MAX_CHARS).contains(&len) {
            return None;
        }
        if seen.insert(query.clone()) {
            queries.push(query);
        }
        if queries.len() > limit {
            return None;
        }
    }
    Some(queries)
}

/// The p-tags a message's mentions publish, or why they would not show as
/// written.
fn mention_tags(
    channel_id: &str,
    content: &str,
    content_mentions: &ContentMentions,
    explicit_mentions: &[String],
    uri_pubkeys: &[String],
) -> Result<Vec<String>, CliError> {
    let has_explicit_mentions = !explicit_mentions.is_empty() || !uri_pubkeys.is_empty();
    let found = content_tags(content, &content_mentions.members, has_explicit_mentions)?;
    let auto_resolved: Vec<String> = found.tags.iter().map(|(_, pk)| pk.clone()).collect();
    let mention_pubkeys = merge_message_mentions(explicit_mentions, uri_pubkeys, &auto_resolved)?;
    let missing = missing_members(&mention_pubkeys, &content_mentions.member_pubkeys);
    if !missing.is_empty() {
        return Err(CliError::Usage(
            serde_json::json!({
                "message": "mentioned pubkeys are not channel members; add them explicitly before retrying",
                "missing_member_pubkeys": missing,
                "add_member_command": format!("buzz channels add-member --channel {channel_id} --pubkey <pubkey> --role <member|bot>"),
            })
            .to_string(),
        ));
    }
    check_rendered_tags(
        content,
        &content_mentions.members,
        &mention_pubkeys,
        &found,
        explicit_mentions,
        uri_pubkeys,
    )?;
    Ok(mention_pubkeys)
}

/// Each member with their newest kind:0's name (highest `created_at`, the
/// lower id on a tie) and their verified profile. An unverified member whose
/// name a verified member shows by is shown with a 10-hex pubkey suffix, as
/// the desktop's profile directory does.
fn members_from(
    member_pubkeys: &[String],
    profile_events: &[serde_json::Value],
    verified: &mut HashMap<String, VerifiedProfile>,
) -> Vec<Member> {
    let key = |e: &serde_json::Value| {
        (
            e.get("created_at").and_then(|v| v.as_u64()),
            std::cmp::Reverse(e.get("id").and_then(|v| v.as_str()).map(str::to_owned)),
        )
    };
    let mut newest: HashMap<&str, &serde_json::Value> = HashMap::new();
    for event in profile_events {
        let Some(pubkey) = event.get("pubkey").and_then(|v| v.as_str()) else {
            continue;
        };
        let entry = newest.entry(pubkey).or_insert(event);
        if key(event) > key(entry) {
            *entry = event;
        }
    }
    let mut members: Vec<Member> = member_pubkeys
        .iter()
        .map(|pubkey| {
            let kind0_name = newest.get(pubkey.as_str()).and_then(|e| {
                let content: serde_json::Value =
                    serde_json::from_str(e.get("content")?.as_str()?).ok()?;
                ["display_name", "name"]
                    .iter()
                    .find_map(|field| profile_name(content.get(*field)?.as_str()?))
            });
            Member {
                pubkey: pubkey.clone(),
                shown_name: None,
                kind0_name,
                verified: verified.remove(pubkey),
            }
        })
        .collect();
    let mut verified_names: HashMap<String, usize> = HashMap::new();
    let mut usernames: HashMap<&str, usize> = HashMap::new();
    for v in members.iter().filter_map(|m| m.verified.as_ref()) {
        *verified_names
            .entry(collision_name(&v.display_name))
            .or_default() += 1;
        *usernames.entry(v.username.as_str()).or_default() += 1;
    }
    let shown: Vec<Option<String>> = members
        .iter()
        .map(|member| {
            let suffixed = |name: &str| format!("{name} ({})", &member.pubkey[..10]);
            let taken = |name: &str, own: usize| {
                verified_names
                    .get(&collision_name(name))
                    .copied()
                    .unwrap_or(0)
                    > own
            };
            match &member.verified {
                Some(v) => (taken(&v.display_name, 1) || usernames[v.username.as_str()] > 1)
                    .then(|| suffixed(&v.display_name)),
                None => member.kind0_name.as_deref().map(|name| {
                    if taken(name, 0) {
                        suffixed(name)
                    } else {
                        name.to_owned()
                    }
                }),
            }
        })
        .collect();
    for (member, shown_name) in members.iter_mut().zip(shown) {
        member.shown_name = shown_name;
    }
    members
}

/// A kind:0 name as the desktop shows it: trimmed, and none when empty or
/// holding a control, line or paragraph separator, or bidi control.
fn profile_name(value: &str) -> Option<String> {
    let name = value.trim();
    let unsafe_char = |c: char| {
        c.is_control()
            || matches!(
                c,
                '\u{2028}' | '\u{2029}' | '\u{061c}' | '\u{200e}' | '\u{200f}'
            )
            || ('\u{202a}'..='\u{202e}').contains(&c)
            || ('\u{2066}'..='\u{2069}').contains(&c)
            || ('\u{fff9}'..='\u{fffb}').contains(&c)
    };
    (!name.is_empty() && !name.contains(unsafe_char)).then(|| name.to_owned())
}

/// A name as the desktop compares namesakes: without default-ignorable code
/// points, trimmed.
fn collision_name(name: &str) -> String {
    name.chars()
        .filter(|&c| !ignorable(c))
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Whether a character is a Unicode default-ignorable code point.
fn ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{17b4}'
            | '\u{17b5}'
            | '\u{3164}'
            | '\u{feff}'
            | '\u{ffa0}'
    ) || ('\u{180b}'..='\u{180f}').contains(&c)
        || ('\u{200b}'..='\u{200f}').contains(&c)
        || ('\u{202a}'..='\u{202e}').contains(&c)
        || ('\u{2060}'..='\u{206f}').contains(&c)
        || ('\u{fe00}'..='\u{fe0f}').contains(&c)
        || ('\u{fff0}'..='\u{fff8}').contains(&c)
        || ('\u{1bca0}'..='\u{1bca3}').contains(&c)
        || ('\u{1d173}'..='\u{1d17a}').contains(&c)
        || ('\u{e0000}'..='\u{e0fff}').contains(&c)
}

fn normalize_explicit_mentions(values: &[String]) -> Result<Vec<String>, CliError> {
    let mut normalized = Vec::new();
    for value in values {
        let pubkey = PublicKey::parse(value.trim())
            .map_err(|_| CliError::Usage(format!("invalid --mention pubkey: {value}")))?;
        let hex = pubkey.to_hex();
        if !normalized.contains(&hex) {
            normalized.push(hex);
        }
    }
    if normalized.len() > MENTION_CAP {
        return Err(CliError::Usage(format!(
            "too many --mention values (max {MENTION_CAP})"
        )));
    }
    Ok(normalized)
}

fn merge_message_mentions(
    explicit: &[String],
    uri_pubkeys: &[String],
    auto_resolved: &[String],
) -> Result<Vec<String>, CliError> {
    let mut mentions = Vec::new();
    for pubkey in explicit
        .iter()
        .chain(uri_pubkeys.iter())
        .chain(auto_resolved.iter())
    {
        if !mentions.contains(pubkey) {
            mentions.push(pubkey.clone());
        }
    }
    if mentions.len() > MENTION_CAP {
        return Err(CliError::Usage(format!(
            "too many unique message mentions (max {MENTION_CAP})"
        )));
    }
    Ok(mentions)
}

fn missing_members(mentions: &[String], members: &[String]) -> Vec<String> {
    let members: std::collections::HashSet<&str> = members.iter().map(String::as_str).collect();
    mentions
        .iter()
        .filter(|pk| !members.contains(pk.as_str()))
        .cloned()
        .collect()
}

fn event_mention_pubkeys(event: &nostr::Event) -> Vec<String> {
    event
        .tags
        .iter()
        .filter_map(|tag| {
            let parts = tag.as_slice();
            (parts.first().map(String::as_str) == Some("p"))
                .then(|| parts.get(1).cloned())
                .flatten()
        })
        .collect()
}

/// Fetch raw events for `filter` via the relay's `/query` endpoint.
/// Returns `None` on any I/O or parse failure.
async fn fetch_events(
    client: &BuzzClient,
    filter: &serde_json::Value,
) -> Option<Vec<serde_json::Value>> {
    let raw = client.query(filter).await.ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    parsed.as_array().cloned()
}

/// Extract member pubkeys (the `p` tag values) from a single 39002 event.
async fn fetch_member_pubkeys(
    client: &BuzzClient,
    filter: &serde_json::Value,
) -> Option<Vec<String>> {
    let events = fetch_events(client, filter).await?;
    Some(parse_member_pubkeys(events.first()?))
}

/// Parse member pubkeys from a kind 39002 event JSON value.
///
/// Filters and canonicalizes via `nostr::PublicKey::from_hex` — matching
/// MCP's typed-Nostr behavior so both surfaces accept exactly the same
/// pubkeys, once each. Pure helper, split out for testing.
fn parse_member_pubkeys(event: &serde_json::Value) -> Vec<String> {
    let Some(tags) = event.get("tags").and_then(|t| t.as_array()) else {
        return vec![];
    };
    let mut seen = std::collections::HashSet::new();
    tags.iter()
        .filter_map(|t| {
            let arr = t.as_array()?;
            if arr.first()?.as_str()? != "p" {
                return None;
            }
            let pk = arr.get(1)?.as_str()?;
            PublicKey::from_hex(pk).ok().map(|k| k.to_hex())
        })
        .filter(|pk| seen.insert(pk.clone()))
        .collect()
}

pub async fn cmd_get_messages(
    client: &BuzzClient,
    channel_id: &str,
    limit: Option<u32>,
    before: Option<i64>,
    since: Option<i64>,
    kinds: Option<&str>,
    format: &crate::OutputFormat,
) -> Result<(), CliError> {
    validate_uuid(channel_id)?;
    let limit = limit.unwrap_or(50).min(200);

    let mut filter = serde_json::json!({
        "kinds": [9, 40002, 40008, 45001, 45003],
        "#h": [channel_id],
        "limit": limit
    });

    // If specific kinds requested, override
    if let Some(k) = kinds {
        filter["kinds"] = serde_json::json!(parse_kinds(k)?);
    }

    if let Some(b) = before {
        filter["until"] = serde_json::json!(b);
    }
    if let Some(s) = since {
        filter["since"] = serde_json::json!(s);
    }

    let resp = client.query(&filter).await?;
    let mut events: Vec<serde_json::Value> = serde_json::from_str(&resp).unwrap_or_default();
    events.sort_by_key(|e| e.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0));
    let normalized = normalize_events(&events);
    println!("{}", format_events(&normalized, format));
    Ok(())
}

pub fn resolve_thread_target(
    expected_channel_id: Uuid,
    event_id: &str,
    expected_root_id: Option<&str>,
    selected_event: &serde_json::Value,
) -> Result<String, CliError> {
    let actual_channel_id = channel_id_from_event(event_id, selected_event)?;
    if actual_channel_id != expected_channel_id {
        return Err(CliError::Usage(format!(
            "event {event_id} does not belong to channel {expected_channel_id}"
        )));
    }
    let root_event_id = thread_ref_from_event(event_id, selected_event)?
        .root_event_id
        .to_hex();
    if expected_root_id.is_some_and(|expected| expected != root_event_id) {
        return Err(CliError::Usage(
            "Buzz message link thread root does not match the selected message".into(),
        ));
    }
    Ok(root_event_id)
}

pub async fn cmd_get_thread(
    client: &BuzzClient,
    channel_id: &str,
    event_id: &str,
    expected_root_id: Option<&str>,
    limit: Option<u32>,
    depth_limit: Option<u32>,
    format: &crate::OutputFormat,
) -> Result<(), CliError> {
    let expected_channel_id = parse_uuid(channel_id)?;
    validate_hex64(event_id)?;
    let selected_event = fetch_event(client, event_id).await?;
    let root_event_id = resolve_thread_target(
        expected_channel_id,
        event_id,
        expected_root_id,
        &selected_event,
    )?;
    let limit = limit.unwrap_or(100).min(500);

    let mut reply_filter = serde_json::json!({
        "kinds": [9, 40002, 40003, 40008, 45003],
        "#h": [channel_id],
        "#e": [root_event_id.as_str()],
        "limit": limit
    });
    if let Some(d) = depth_limit {
        reply_filter["depth_limit"] = serde_json::json!(d);
    }
    let root_filter = serde_json::json!({
        "ids": [root_event_id.as_str()],
        "#h": [channel_id],
        "limit": 1
    });
    let resp = client.query_multi(&[reply_filter, root_filter]).await?;
    let mut events: Vec<serde_json::Value> = serde_json::from_str(&resp).unwrap_or_default();
    events.sort_by_key(|event| {
        event
            .get("created_at")
            .and_then(|value| value.as_u64())
            .unwrap_or(0)
    });
    let normalized = normalize_events(&events);
    println!("{}", format_events(&normalized, format));
    Ok(())
}

/// Kinds searched when `--kinds` is not supplied: chat, channel metadata,
/// forum posts, and forum comments.
const DEFAULT_SEARCH_KINDS: &[u16] = &[9, 40002, 45001, 45003];

#[allow(clippy::too_many_arguments)]
pub async fn cmd_search(
    client: &BuzzClient,
    query: Option<&str>,
    author: Option<&str>,
    since: Option<i64>,
    before: Option<i64>,
    before_id: Option<&str>,
    channel: Option<&str>,
    kinds: &[u16],
    limit: Option<u32>,
    format: &crate::OutputFormat,
) -> Result<(), CliError> {
    if query.is_none() && author.is_none() {
        return Err(CliError::Usage(
            "at least one of --query or --author is required".into(),
        ));
    }
    // Validate every flag before resolving the author, so a bad flag fails
    // without a relay round trip.
    search_filter(query, None, since, before, before_id, channel, kinds, None)?;

    let author_hex = match author {
        Some(a) => Some(resolve_author(client, a).await?),
        None => None,
    };

    let filter = search_filter(
        query,
        author_hex.as_deref(),
        since,
        before,
        before_id,
        channel,
        kinds,
        limit,
    )?;
    let resp = client.query(&filter).await?;
    let mut events: Vec<serde_json::Value> = serde_json::from_str(&resp).unwrap_or_default();
    // The full-text path returns relevance order; a pure author/time query has
    // no relevance, so present newest-first like `messages get`.
    if query.is_none() {
        events.sort_by_key(|e| {
            std::cmp::Reverse(e.get("created_at").and_then(|v| v.as_u64()).unwrap_or(0))
        });
    }
    let normalized = normalize_events(&events);
    println!("{}", format_events(&normalized, format));
    Ok(())
}

/// The relay filter for `messages search`.
///
/// `before` (also spelled `--until`) maps to `until`; `before_id` adds the
/// relay's composite `(until, before_id)` cursor, so an author-only search
/// pages back with the last result's `created_at` and `id`. Full-text results
/// are ranked by relevance, not time, so `before_id` is rejected with `query`.
/// `channel` becomes an `#h` filter and a non-empty `kinds` replaces
/// [`DEFAULT_SEARCH_KINDS`]. Omitting `channel` and `kinds` produces the same
/// object the command sent before those flags existed.
#[allow(clippy::too_many_arguments)]
fn search_filter(
    query: Option<&str>,
    author_hex: Option<&str>,
    since: Option<i64>,
    before: Option<i64>,
    before_id: Option<&str>,
    channel: Option<&str>,
    kinds: &[u16],
    limit: Option<u32>,
) -> Result<serde_json::Value, CliError> {
    if let (Some(s), Some(b)) = (since, before) {
        if s > b {
            return Err(CliError::Usage(
                "--since must not be later than --until/--before".into(),
            ));
        }
    }
    if let Some(c) = channel {
        validate_uuid(c)?;
    }
    if let Some(bid) = before_id {
        if query.is_some() {
            return Err(CliError::Usage(
                "--before-id cannot be combined with --query: full-text results are ranked by relevance, not time".into(),
            ));
        }
        if before.is_none() {
            return Err(CliError::Usage("--before-id requires --before".into()));
        }
        validate_hex64(bid)?;
    }
    let kind_list: &[u16] = if kinds.is_empty() {
        DEFAULT_SEARCH_KINDS
    } else {
        kinds
    };
    let mut filter = serde_json::json!({
        "kinds": kind_list,
        "limit": limit.unwrap_or(20).min(100)
    });
    if let Some(q) = query {
        filter["search"] = serde_json::json!(q);
    }
    if let Some(pk) = author_hex {
        filter["authors"] = serde_json::json!([pk]);
    }
    if let Some(s) = since {
        filter["since"] = serde_json::json!(s);
    }
    if let Some(b) = before {
        filter["until"] = serde_json::json!(b);
    }
    if let Some(bid) = before_id {
        filter["before_id"] = serde_json::json!(bid.to_ascii_lowercase());
    }
    if let Some(c) = channel {
        filter["#h"] = serde_json::json!([c]);
    }
    Ok(filter)
}

/// Resolve an `--author` value to a 64-char hex pubkey.
///
/// Accepts, in order of precedence: 64-char hex (validated), an `npub1…`
/// bech32 key, or a name resolved by [`crate::commands::users::people_named`]
/// (verified names first). A name must match exactly one user — ambiguity is
/// an error listing the candidates rather than a silent mix of authors.
pub(crate) async fn resolve_author(client: &BuzzClient, author: &str) -> Result<String, CliError> {
    let author = author.trim();
    if author.len() == 64 && author.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(author.to_ascii_lowercase());
    }
    if author.starts_with("npub1") {
        return nostr::PublicKey::parse(author)
            .map(|pk| pk.to_hex())
            .map_err(|_| CliError::Usage(format!("invalid npub: {author}")));
    }

    let mut matches = crate::commands::users::people_named(client, author).await?;
    match matches.len() {
        0 => Err(CliError::Usage(format!(
            "no user found with name '{author}' — pass a hex pubkey or npub instead"
        ))),
        1 => Ok(matches.remove(0).0),
        _ => {
            // Cap the candidate listing — some names are shared by dozens of
            // users, and an unbounded list turns the error into a wall of text.
            let shown = 5.min(matches.len());
            let mut listing: Vec<String> = matches[..shown]
                .iter()
                .map(|(pk, name)| format!("{name} ({pk})"))
                .collect();
            if matches.len() > shown {
                listing.push(format!("… and {} more", matches.len() - shown));
            }
            Err(CliError::Usage(format!(
                "name '{author}' is ambiguous — matches: {}. Pass a pubkey instead",
                listing.join(", ")
            )))
        }
    }
}

pub struct SendMessageParams {
    pub channel_id: String,
    pub content: String,
    pub kind: Option<u16>,
    pub reply_to: Option<String>,
    pub broadcast: bool,
    pub files: Vec<String>,
    pub mentions: Vec<String>,
    /// Handles of mentionable groups to mention with `g` tags.
    pub mention_groups: Vec<String>,
    pub from_thread: Option<String>,
}

/// Verify the thread root exists in `channel` and build the provenance tag
/// desktop's "Send to channel" attaches.
async fn resolve_sent_from_thread_tag(
    client: &BuzzClient,
    channel: Uuid,
    root_event_id: &str,
) -> Result<nostr::Tag, CliError> {
    let root_hex = parse_event_id(root_event_id)?.to_hex();
    let root = fetch_event(client, &root_hex).await?;
    sent_from_thread_tag_for_root(channel, &root_hex, &root)
}

fn sent_from_thread_tag_for_root(
    channel: Uuid,
    root_hex: &str,
    root: &serde_json::Value,
) -> Result<nostr::Tag, CliError> {
    if channel_id_from_event(root_hex, root)? != channel {
        return Err(CliError::Usage(format!(
            "--from-thread event {root_hex} is not in channel {channel}"
        )));
    }
    if root.get("kind").and_then(|k| k.as_u64()) != Some(9) {
        return Err(CliError::Usage(format!(
            "--from-thread event {root_hex} is not an ordinary channel message (kind 9)"
        )));
    }
    if let Some(real_root) = root.get("tags").and_then(find_root_from_tags) {
        return Err(CliError::Usage(format!(
            "--from-thread takes a thread root, but {root_hex} is a reply; use {real_root}"
        )));
    }
    let content = root.get("content").and_then(|c| c.as_str()).unwrap_or("");
    Ok(sent_from_thread::build_tag(
        root_hex,
        sent_from_thread::summarize_thread_root(content).as_deref(),
    ))
}

pub async fn cmd_send_message(
    client: &BuzzClient,
    mut p: SendMessageParams,
) -> Result<(), CliError> {
    // Allow '-' to read content from stdin. This keeps callers from having to
    // jam shell-metacharacter-heavy text (backticks, $vars, etc.) through argv
    // quoting — the source of countless self-inflicted command-substitution
    // bugs for agent and human users alike.
    p.content = read_or_stdin(&p.content)?;
    validate_content_size(&p.content)?;
    if let Some(ref r) = p.reply_to {
        validate_hex64(r)?;
    }
    let channel_uuid = parse_uuid(&p.channel_id)?;
    if p.from_thread.is_some() && !matches!(p.kind, None | Some(9)) {
        return Err(CliError::Usage(
            "--from-thread only applies to kind 9 messages".into(),
        ));
    }
    if let Some(k) = p.kind.filter(|k| !matches!(k, 9 | 45001 | 45003)) {
        return Err(CliError::Usage(format!(
            "--kind {k} is not supported (use 9, 45001, or 45003)"
        )));
    }
    let explicit_mentions = normalize_explicit_mentions(&p.mentions)?;
    let groups = if p.mention_groups.is_empty() {
        Vec::new()
    } else {
        crate::commands::groups::resolve_mention_groups(client, &p.mention_groups).await?
    };
    p.content = group_mentions::with_group_handles(&p.content, &groups)?;
    validate_content_size(&p.content)?;
    let group_tags = group_mentions::group_mention_tags(&groups)?;
    // People mentions are read from the text without its group mentions.
    let people_content = group_mentions::without_group_mentions(&p.content, &groups);
    let sent_from_thread_tag = match p.from_thread.as_deref() {
        Some(root) => Some(resolve_sent_from_thread_tag(client, channel_uuid, root).await?),
        None => None,
    };

    let stripped = mention_render::without_code(&people_content);
    let uri_pubkeys = extract_nostr_uris(&stripped);
    // With an explicit identity, @words that name no one or several people
    // are allowed as long as every explicit recipient still renders as a tag
    // (`check_rendered_tags`). Member names that show as one tag add its p-tag.
    let has_explicit_mentions = !explicit_mentions.is_empty() || !uri_pubkeys.is_empty();
    let keys: Vec<String> = explicit_mentions
        .iter()
        .chain(&uri_pubkeys)
        .cloned()
        .collect();
    let mut content_mentions = resolve_content_mentions(
        client,
        &p.channel_id,
        &people_content,
        has_explicit_mentions,
        Some(&keys),
    )
    .await?;
    let mut tagged = mention_tags(
        &p.channel_id,
        &people_content,
        &content_mentions,
        &explicit_mentions,
        &uri_pubkeys,
    );
    // A refusal names namesakes and other holders the search may not have
    // found; a non-member recipient is refused whatever the names say.
    if tagged.is_err()
        && content_mentions.searched
        && missing_members(&keys, &content_mentions.member_pubkeys).is_empty()
    {
        content_mentions.members = all_members(
            client,
            &content_mentions.member_pubkeys,
            content_mentions.authority.as_ref(),
        )
        .await?;
        tagged = mention_tags(
            &p.channel_id,
            &people_content,
            &content_mentions,
            &explicit_mentions,
            &uri_pubkeys,
        );
    }
    let mention_pubkeys = tagged?;

    // Upload files and build imeta tags
    let mut media_tags: Vec<Vec<String>> = Vec::new();
    let mut media_content = String::new();
    for file_path in &p.files {
        let desc = client.upload_file(file_path).await?;
        let name = attachment_name(file_path);
        let mut tag = crate::client::build_imeta_tag(&desc);
        tag.push(format!("filename {name}"));
        media_tags.push(tag);
        media_content.push('\n');
        media_content.push_str(&attachment_markdown(&name, &desc));
    }
    let final_content = if media_content.is_empty() {
        p.content.clone()
    } else {
        format!("{}{media_content}", p.content)
    };

    // Build thread ref if replying. `--reply-to` is the immediate parent; the
    // thread root is derived from the parent's NIP-10 tags via the relay.
    let thread_ref = if let Some(ref r) = p.reply_to {
        Some(resolve_thread_ref(client, r).await?)
    } else {
        None
    };

    let mention_refs: Vec<&str> = mention_pubkeys.iter().map(String::as_str).collect();

    let builder = match p.kind {
        Some(45001) => {
            buzz_sdk::build_forum_post(channel_uuid, &final_content, &mention_refs, &media_tags)
                .map_err(|e| CliError::Other(format!("build_forum_post failed: {e}")))?
        }
        Some(45003) => {
            let tr = thread_ref.as_ref().ok_or_else(|| {
                CliError::Usage("--reply-to is required for forum comments (kind 45003)".into())
            })?;
            buzz_sdk::build_forum_comment(
                channel_uuid,
                &final_content,
                tr,
                &mention_refs,
                &media_tags,
            )
            .map_err(|e| CliError::Other(format!("build_forum_comment failed: {e}")))?
        }
        None | Some(9) => {
            // Forum builders (45001, 45003) do not accept emoji tags, so only
            // kind 9 pays for the palette lookup.
            let emoji_tags =
                crate::commands::emoji::emoji_tags_for_content(client, &final_content).await;
            let builder = buzz_sdk::build_message(
                channel_uuid,
                &final_content,
                thread_ref.as_ref(),
                &mention_refs,
                p.broadcast,
                &media_tags,
                &emoji_tags,
            )
            .map_err(|e| CliError::Other(format!("build_message failed: {e}")))?;
            match sent_from_thread_tag {
                Some(tag) => builder.tag(tag),
                None => builder,
            }
        }
        Some(k) => {
            return Err(CliError::Usage(format!(
                "--kind {k} is not supported (use 9, 45001, or 45003)"
            )))
        }
    };

    let event = client.sign_event(builder.tags(group_tags)).await?;
    let emitted_mentions = event_mention_pubkeys(&event);
    let resp = client.submit_event(event).await?;
    let mut output: serde_json::Value = serde_json::from_str(&normalize_write_response(&resp))
        .unwrap_or_else(|_| serde_json::json!({ "response": resp }));
    if let Some(object) = output.as_object_mut() {
        object.insert(
            "mention_pubkeys".into(),
            serde_json::json!(emitted_mentions),
        );
        if !groups.is_empty() {
            let ids: Vec<String> = groups.iter().map(|(_, id)| id.to_string()).collect();
            object.insert("mention_group_ids".into(), serde_json::json!(ids));
        }
    }
    println!("{output}");
    Ok(())
}

pub struct SendDiffParams {
    pub channel_id: String,
    pub diff: String,
    pub repo_url: String,
    pub commit_sha: String,
    pub file_path: Option<String>,
    pub parent_commit_sha: Option<String>,
    pub source_branch: Option<String>,
    pub target_branch: Option<String>,
    pub pr_number: Option<u32>,
    pub language: Option<String>,
    pub description: Option<String>,
    pub reply_to: Option<String>,
}

pub async fn cmd_send_diff_message(client: &BuzzClient, p: SendDiffParams) -> Result<(), CliError> {
    if let Some(r) = &p.reply_to {
        validate_hex64(r)?;
    }

    // Branch pairing: both or neither
    match (&p.source_branch, &p.target_branch) {
        (Some(_), None) | (None, Some(_)) => {
            return Err(CliError::Usage(
                "--source-branch and --target-branch must both be provided or both omitted".into(),
            ));
        }
        _ => {}
    }

    let channel_uuid = parse_uuid(&p.channel_id)?;

    // Read diff from stdin if "--diff -"
    let diff_content = read_or_stdin(&p.diff)?;

    // Truncate at 60 KiB hunk boundary
    let (diff, truncated) = truncate_diff(&diff_content, MAX_DIFF_BYTES);

    // Language inference: explicit flag wins, then infer from file path
    let language = p
        .language
        .clone()
        .or_else(|| p.file_path.as_deref().and_then(infer_language));

    // NIP-31 alt tag
    let alt = match (&p.file_path, &p.description) {
        (Some(fp), Some(desc)) => format!("Diff: {} — {}", fp, desc),
        (Some(fp), None) => format!("Diff: {}", fp),
        _ => "Diff".to_string(),
    };

    // `--reply-to` is the immediate parent; the thread root is derived from
    // the parent's NIP-10 tags via the relay.
    let thread_ref = if let Some(r) = &p.reply_to {
        Some(resolve_thread_ref(client, r).await?)
    } else {
        None
    };

    let branch = match (&p.source_branch, &p.target_branch) {
        (Some(src), Some(tgt)) => Some((src.clone(), tgt.clone())),
        _ => None,
    };

    let diff_meta = DiffMeta {
        repo_url: p.repo_url.clone(),
        commit_sha: p.commit_sha.clone(),
        file_path: p.file_path.clone(),
        parent_commit: p.parent_commit_sha.clone(),
        branch,
        pr_number: p.pr_number,
        language,
        description: p.description.clone(),
        truncated,
        alt_text: Some(alt),
    };

    let builder =
        buzz_sdk::build_diff_message(channel_uuid, &diff, &diff_meta, thread_ref.as_ref())
            .map_err(|e| CliError::Other(format!("build_diff_message failed: {e}")))?;

    let event = client.sign_event(builder).await?;

    let resp = client.submit_event(event).await?;
    println!("{}", normalize_write_response(&resp));
    Ok(())
}

pub async fn cmd_delete_message(
    client: &BuzzClient,
    event_id: &str,
    action_id: Option<Uuid>,
    reason_code: Option<&str>,
    public_reason: Option<&str>,
) -> Result<(), CliError> {
    validate_hex64(event_id)?;

    // Resolve channel_id from the event's h-tag
    let channel_uuid = resolve_channel_id(client, event_id).await?;
    let target_eid = parse_event_id(event_id)?;

    let builder = buzz_sdk::build_delete_message_with_options(
        channel_uuid,
        target_eid,
        DeleteMessageOptions {
            action_id,
            reason_code,
            public_reason,
        },
    )
    .map_err(|e| CliError::Other(format!("build_delete_message failed: {e}")))?;

    let event = client.sign_event(builder).await?;

    let resp = client.submit_event(event).await?;
    println!("{}", normalize_write_response(&resp));
    Ok(())
}

/// Vote on a forum post or comment.
pub async fn cmd_vote_on_post(
    client: &BuzzClient,
    event_id: &str,
    direction: &str,
) -> Result<(), CliError> {
    validate_hex64(event_id)?;
    let vote_dir = match direction {
        "up" => VoteDirection::Up,
        "down" => VoteDirection::Down,
        _ => {
            return Err(CliError::Usage(format!(
                "--direction must be 'up' or 'down' (got: {direction})"
            )))
        }
    };

    // Resolve channel_id from the event's h-tag
    let channel_uuid = resolve_channel_id(client, event_id).await?;
    let target_eid = parse_event_id(event_id)?;

    let builder = buzz_sdk::build_vote(channel_uuid, target_eid, vote_dir)
        .map_err(|e| CliError::Other(format!("build_vote failed: {e}")))?;

    let event = client.sign_event(builder).await?;

    let resp = client.submit_event(event).await?;
    println!("{}", normalize_write_response(&resp));
    Ok(())
}

pub async fn dispatch(
    cmd: crate::MessagesCmd,
    client: &BuzzClient,
    format: &crate::OutputFormat,
) -> Result<(), CliError> {
    use crate::MessagesCmd;
    match cmd {
        MessagesCmd::Send {
            channel,
            content,
            kind,
            reply_to,
            broadcast,
            files,
            mentions,
            mention_groups,
            from_thread,
        } => {
            cmd_send_message(
                client,
                SendMessageParams {
                    channel_id: channel,
                    content,
                    kind,
                    reply_to,
                    broadcast,
                    files,
                    mentions,
                    mention_groups,
                    from_thread,
                },
            )
            .await
        }
        MessagesCmd::SendDiff {
            channel,
            diff,
            repo,
            commit,
            file,
            parent_commit,
            source_branch,
            target_branch,
            pr,
            lang,
            description,
            reply_to,
        } => {
            cmd_send_diff_message(
                client,
                SendDiffParams {
                    channel_id: channel,
                    diff,
                    repo_url: repo,
                    commit_sha: commit,
                    file_path: file,
                    parent_commit_sha: parent_commit,
                    source_branch,
                    target_branch,
                    pr_number: pr,
                    language: lang,
                    description,
                    reply_to,
                },
            )
            .await
        }
        MessagesCmd::Edit {
            event,
            content,
            clear_attachments,
        } => edit::edit_message(client, &event, &content, clear_attachments).await,
        MessagesCmd::Delete {
            event,
            action_id,
            reason_code,
            public_reason,
        } => {
            cmd_delete_message(
                client,
                &event,
                action_id,
                reason_code.as_deref(),
                public_reason.as_deref(),
            )
            .await
        }
        MessagesCmd::Report {
            channel,
            event,
            pubkey,
            reason,
            note,
        } => {
            super::message_report::cmd_report_message(
                client,
                super::message_report::ReportParams {
                    channel: channel.as_deref(),
                    event: event.as_deref(),
                    pubkey: pubkey.as_deref(),
                    reason: &reason,
                    note: note.as_deref(),
                },
            )
            .await
        }
        MessagesCmd::Get {
            channel,
            limit,
            before,
            since,
            kinds,
        } => {
            cmd_get_messages(
                client,
                &channel,
                limit,
                before,
                since,
                kinds.as_deref(),
                format,
            )
            .await
        }
        MessagesCmd::Thread {
            channel,
            event,
            link,
            limit,
            depth_limit,
        } => {
            let (channel, event, expected_root) =
                match link {
                    Some(link) => {
                        let parsed = crate::links::parse_message_link(&link)?;
                        (parsed.channel_id, parsed.message_id, parsed.thread_root_id)
                    }
                    None => match (channel, event) {
                        (Some(channel), Some(event)) => (channel, event, None),
                        _ => return Err(CliError::Usage(
                            "messages thread requires either --link or both --channel and --event"
                                .into(),
                        )),
                    },
                };
            cmd_get_thread(
                client,
                &channel,
                &event,
                expected_root.as_deref(),
                limit,
                depth_limit,
                format,
            )
            .await
        }
        MessagesCmd::Search {
            query,
            author,
            since,
            before,
            before_id,
            channel,
            kinds,
            limit,
        } => {
            cmd_search(
                client,
                query.as_deref(),
                author.as_deref(),
                since,
                before,
                before_id.as_deref(),
                channel.as_deref(),
                &kinds,
                limit,
                format,
            )
            .await
        }
        MessagesCmd::Vote { event, direction } => {
            cmd_vote_on_post(client, &event, &direction).await
        }
    }
}

/// A file's name as relay filename metadata takes it: its basename with
/// control characters and path separators as spaces, capped at 255 UTF-8 bytes.
fn attachment_name(file_path: &str) -> String {
    let base = std::path::Path::new(file_path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut name = String::new();
    for c in base.chars() {
        let c = if c.is_control() || c == '/' || c == '\\' {
            ' '
        } else {
            c
        };
        if name.len() + c.len_utf8() > 255 {
            break;
        }
        name.push(c);
    }
    match name.trim() {
        "" => "File".to_string(),
        trimmed => trimmed.to_string(),
    }
}

/// An uploaded file's Markdown link: inline media embeds, other files link.
fn attachment_markdown(name: &str, desc: &crate::client::BlobDescriptor) -> String {
    let mut label = String::new();
    for c in name.chars() {
        if "\\`*_{}[]()!<>&".contains(c) {
            label.push('\\');
        }
        label.push(c);
    }
    let embed = matches!(
        desc.mime_type.as_str(),
        "image/jpeg" | "image/png" | "image/gif" | "image/webp" | "video/mp4"
    );
    format!("{}[{label}](<{}>)", if embed { "!" } else { "" }, desc.url)
}

/// A `--kinds` list: comma-separated event kinds, each 0–65535.
fn parse_kinds(list: &str) -> Result<Vec<u16>, CliError> {
    list.split(',')
        .map(|s| {
            s.trim()
                .parse()
                .map_err(|_| CliError::Usage(format!("--kinds: invalid kind {s:?}")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn search_filter_pages_by_composite_cursor() {
        use super::{search_filter, CliError};
        let pk = "a".repeat(64);
        let id = "B".repeat(64);

        // No cursor flags: the filter is unchanged from before.
        assert_eq!(
            search_filter(None, Some(&pk), Some(100), None, None, None, &[], None).unwrap(),
            serde_json::json!({
                "kinds": [9, 40002, 45001, 45003],
                "limit": 20,
                "authors": [pk],
                "since": 100
            })
        );

        // --before maps to `until`; --before-id rides along, lowercased.
        assert_eq!(
            search_filter(
                None,
                Some(&pk),
                Some(100),
                Some(200),
                Some(&id),
                None,
                &[],
                Some(500)
            )
            .unwrap(),
            serde_json::json!({
                "kinds": [9, 40002, 45001, 45003],
                "limit": 100,
                "authors": [pk],
                "since": 100,
                "until": 200,
                "before_id": "b".repeat(64)
            })
        );

        // --before alone is a plain time bound, allowed with --query.
        let f = search_filter(Some("q"), None, None, Some(200), None, None, &[], None).unwrap();
        assert_eq!(f["until"], 200);
        assert_eq!(f["search"], "q");
        assert!(f.get("before_id").is_none());

        for (query, before, before_id) in [
            (Some("q"), Some(200), Some(id.as_str())), // relevance order has no cursor
            (None, None, Some(id.as_str())),           // before_id needs until
            (None, Some(200), Some("short")),          // malformed id
        ] {
            assert!(
                matches!(
                    search_filter(query, Some(&pk), None, before, before_id, None, &[], None),
                    Err(CliError::Usage(_))
                ),
                "{query:?} {before:?} {before_id:?}"
            );
        }
    }

    #[test]
    fn parse_kinds_rejects_any_invalid_kind() {
        use super::{parse_kinds, CliError};
        assert_eq!(parse_kinds("9, 40002").unwrap(), vec![9, 40002]);
        for bad in ["bad", "65536", "9,typo", "", "-1"] {
            assert!(matches!(parse_kinds(bad), Err(CliError::Usage(_))), "{bad}");
        }
    }

    #[test]
    fn attachments_embed_media_and_link_other_files() {
        use super::{attachment_markdown, attachment_name};
        let blob = |mime: &str| crate::client::BlobDescriptor {
            url: "https://r.example/media/x.bin".into(),
            sha256: "x".into(),
            size: 1,
            mime_type: mime.into(),
            uploaded: 0,
            dim: None,
            blurhash: None,
            thumb: None,
            duration: None,
        };
        assert_eq!(
            attachment_markdown("notes [v1].txt", &blob("application/octet-stream")),
            "[notes \\[v1\\].txt](<https://r.example/media/x.bin>)"
        );
        assert_eq!(
            attachment_markdown("a.png", &blob("image/png")),
            "![a.png](<https://r.example/media/x.bin>)"
        );
        assert_eq!(attachment_name("/tmp/dir/report.pdf"), "report.pdf");
        assert_eq!(attachment_name("/tmp/a\nb.txt"), "a b.txt");
        assert_eq!(attachment_name("/"), "File");
        // On Windows a backslash is a path separator, not part of the name.
        #[cfg(unix)]
        assert_eq!(attachment_name("/tmp/a\\b.txt"), "a b.txt");
    }

    use super::{
        channel_id_from_event, cmd_get_thread, cmd_send_message, event_mention_pubkeys,
        find_root_from_tags, merge_message_mentions, missing_members, normalize_explicit_mentions,
        parse_member_pubkeys, resolve_thread_target, sent_from_thread_tag_for_root,
        thread_ref_from_event, thread_ref_from_parent_tags, BuzzClient, CliError, Uuid,
    };
    use buzz_sdk::mentions::{
        extract_at_mentions_with_known, extract_at_names, match_names_to_profiles, MentionProfile,
    };
    use nostr::Keys;
    use nostr::PublicKey;
    use serde_json::json;

    const ID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const PUBKEY: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    // Three real pubkeys (lowercase 64-char hex) used by parse_member_pubkeys tests.
    // See the test's own comment on what `PublicKey::from_hex` actually validates.
    const PK_VALID_A: &str = "35c18ae273fccfaf80d629e20e7f8721b90499379addff533054acc2504c12b4";
    const PK_VALID_B: &str = "c6237ef84fa537c78dcee78efd2d4e59f728859c7f194da42ac51ededfa0be05";
    const PK_VALID_C: &str = "f4a42a97e594b77bdbd8ee35191c8b28a94a4cb871d96f32921558275421fb68";

    #[tokio::test]
    async fn malformed_channel_is_rejected_before_thread_fetch() {
        let client = BuzzClient::new(
            "http://127.0.0.1:1".into(),
            crate::credentials::Credentials::from_keys(Keys::generate()),
        )
        .unwrap();
        let error = cmd_get_thread(
            &client,
            "not-a-uuid",
            ID_A,
            None,
            None,
            None,
            &crate::OutputFormat::Json,
        )
        .await
        .unwrap_err();

        assert!(matches!(error, CliError::Usage(_)));
        assert!(error.to_string().contains("invalid UUID"));
    }

    #[test]
    fn selected_event_derives_authoritative_channel_and_root() {
        let channel = "123e4567-e89b-12d3-a456-426614174000";
        let event = json!({
            "tags": [
                ["h", channel],
                ["e", ID_A, "", "root"],
                ["e", ID_B, "", "reply"],
            ]
        });

        assert_eq!(
            channel_id_from_event(ID_B, &event).unwrap().to_string(),
            channel
        );
        assert_eq!(
            thread_ref_from_event(ID_B, &event)
                .unwrap()
                .root_event_id
                .to_hex(),
            ID_A
        );
    }

    #[test]
    fn from_thread_accepts_only_top_level_kind_9_roots_in_the_channel() {
        let channel = "123e4567-e89b-12d3-a456-426614174000";
        let other = "123e4567-e89b-12d3-a456-426614174001";
        let channel_uuid = Uuid::parse_str(channel).unwrap();
        let root = |kind: u64, h: &str| json!({"kind": kind, "content": "hi", "tags": [["h", h]]});

        let tag = sent_from_thread_tag_for_root(channel_uuid, ID_A, &root(9, channel)).unwrap();
        assert_eq!(tag.as_slice()[1], ID_A);

        for kind in [40002, 40008, 45001, 45003] {
            let err = sent_from_thread_tag_for_root(channel_uuid, ID_A, &root(kind, channel))
                .unwrap_err();
            assert!(matches!(err, CliError::Usage(_)), "kind {kind}");
            assert!(err.to_string().contains("kind 9"), "kind {kind}");
        }
        let no_kind = json!({"content": "hi", "tags": [["h", channel]]});
        assert!(sent_from_thread_tag_for_root(channel_uuid, ID_A, &no_kind).is_err());
        assert!(sent_from_thread_tag_for_root(channel_uuid, ID_A, &root(9, other)).is_err());
        let reply = json!({"kind": 9, "tags": [["h", channel], ["e", ID_B, "", "reply"]]});
        assert!(sent_from_thread_tag_for_root(channel_uuid, ID_A, &reply)
            .unwrap_err()
            .to_string()
            .contains(ID_B));
    }

    #[test]
    fn selected_event_requires_a_valid_channel_tag() {
        let missing = json!({"tags": []});
        let malformed = json!({"tags": [["h", "not-a-uuid"]]});
        assert!(channel_id_from_event(ID_A, &missing).is_err());
        assert!(channel_id_from_event(ID_A, &malformed).is_err());
    }

    #[test]
    fn thread_target_rejects_wrong_channel_or_root_hint() {
        let channel = "123e4567-e89b-12d3-a456-426614174000";
        let other_channel = "123e4567-e89b-12d3-a456-426614174001";
        let selected = json!({
            "tags": [["h", channel], ["e", ID_A, "", "root"], ["e", ID_B, "", "reply"]]
        });

        assert!(resolve_thread_target(
            Uuid::parse_str(other_channel).unwrap(),
            ID_B,
            Some(ID_A),
            &selected,
        )
        .is_err());
        assert!(resolve_thread_target(
            Uuid::parse_str(channel).unwrap(),
            ID_B,
            Some(ID_B),
            &selected,
        )
        .is_err());
        assert_eq!(
            resolve_thread_target(
                Uuid::parse_str(channel).unwrap(),
                ID_B,
                Some(ID_A),
                &selected,
            )
            .unwrap(),
            ID_A
        );
    }

    #[test]
    fn root_marker_wins_over_reply_marker() {
        let tags = json!([
            ["e", ID_A, "", "root"],
            ["e", ID_B, "", "reply"],
            ["p", PUBKEY],
        ]);
        assert_eq!(find_root_from_tags(&tags).as_deref(), Some(ID_A));
    }

    #[test]
    fn root_marker_without_reply_is_top_level() {
        let tags = json!([["e", ID_A, "", "root"], ["p", PUBKEY],]);
        assert!(find_root_from_tags(&tags).is_none());
    }

    #[test]
    fn root_only_parent_starts_cli_reply_thread_at_parent() {
        let tags = json!([["e", ID_A, "", "root"]]);
        let parent = nostr::EventId::from_hex(ID_B).expect("valid parent id");

        let thread_ref = thread_ref_from_parent_tags(parent, ID_B, &tags).expect("thread ref");

        assert_eq!(thread_ref.parent_event_id, parent);
        assert_eq!(thread_ref.root_event_id, parent);
    }

    #[test]
    fn reply_only_falls_back_to_reply_target() {
        // Direct reply to a top-level message — the parent's only e-tag is a
        // "reply" marker pointing at it; treat the reply target as the root.
        let tags = json!([["e", ID_B, "", "reply"], ["p", PUBKEY],]);
        assert_eq!(find_root_from_tags(&tags).as_deref(), Some(ID_B));
    }

    #[test]
    fn no_thread_markers_returns_none() {
        let tags = json!([["p", PUBKEY], ["h", "channel-uuid"],]);
        assert!(find_root_from_tags(&tags).is_none());
    }

    #[test]
    fn unmarked_e_tag_ignored() {
        // NIP-10 deprecated positional markers; ignore e-tags lacking an
        // explicit "root"/"reply" marker rather than guessing.
        let tags = json!([["e", ID_A], ["e", ID_B, ""],]);
        assert!(find_root_from_tags(&tags).is_none());
    }

    #[test]
    fn malformed_tags_are_skipped_and_root_only_is_top_level() {
        // Invalid entries are ignored, leaving a valid root-only marker; the
        // shared collapse rule still classifies that parent as top-level.
        let tags = json!([
            "not-an-array",
            ["e"],
            ["e", "short"],
            ["e", ID_A, "", "root"],
        ]);
        assert!(find_root_from_tags(&tags).is_none());
    }

    #[test]
    fn malformed_marker_id_is_ignored() {
        // Parent event has a "root" marker whose value isn't a valid 64-hex
        // event id (other-client bug, relay-accepted). Treat the marker as
        // absent so the caller falls back to root == parent rather than
        // failing to send the reply.
        let tags = json!([["e", "not-a-valid-id", "", "root"], ["p", PUBKEY],]);
        assert!(find_root_from_tags(&tags).is_none());
    }

    #[test]
    fn malformed_root_does_not_shadow_valid_reply() {
        // If "root" is malformed but "reply" is valid, fall back to "reply".
        let tags = json!([["e", "garbage", "", "root"], ["e", ID_B, "", "reply"],]);
        assert_eq!(find_root_from_tags(&tags).as_deref(), Some(ID_B));
    }

    #[test]
    fn non_array_input_returns_none() {
        assert!(find_root_from_tags(&json!({})).is_none());
        assert!(find_root_from_tags(&json!(null)).is_none());
    }

    //
    // These tests don't hit the network — they prove that *given* the
    // events the relay returns, the CLI's parse + match wiring produces
    // the right pubkeys. The async I/O wrapper around them is one
    // straight line; the pure stages it composes are exercised here and
    // in buzz-sdk.

    /// End-to-end (sans I/O): body text → extracted names → matched
    /// member pubkeys, using realistic 39002 + kind:0 event JSON.
    /// This is the regression guard for the previous stub that always
    /// returned `vec![]`.
    #[test]
    fn cli_pipeline_resolves_body_at_names_to_member_pubkeys() {
        // kind 39002 channel-members event with three members.
        let members_event = json!({
            "kind": 39002,
            "tags": [
                ["d", "00000000-0000-0000-0000-000000000000"],
                ["p", PK_VALID_A, "", "member"],
                ["p", PK_VALID_B, "", "member"],
                ["p", PK_VALID_C, "", "member"],
            ],
            "content": "",
        });
        assert_eq!(
            parse_member_pubkeys(&members_event),
            vec![PK_VALID_A, PK_VALID_B, PK_VALID_C]
        );

        // Three kind:0 profile events.
        let entries = vec![
            MentionProfile {
                pubkey: PK_VALID_A,
                content_json: r#"{"display_name":"Alice"}"#,
            },
            MentionProfile {
                pubkey: PK_VALID_B,
                content_json: r#"{"display_name":"Bob"}"#,
            },
            MentionProfile {
                pubkey: PK_VALID_C,
                content_json: r#"{"name":"Carol"}"#,
            },
        ];

        // Body mentions Alice and Carol (display_name fallback to `name`).
        let names = extract_at_names("hello @alice and @CAROL");
        let resolved = match_names_to_profiles(&names, &entries);
        assert_eq!(resolved, vec![PK_VALID_A, PK_VALID_C]);
    }

    #[test]
    fn cli_pipeline_resolves_multiword_display_names() {
        let profile_events: Vec<serde_json::Value> = vec![
            json!({
                "pubkey": PK_VALID_A,
                "content": r#"{"display_name":"Ada Quill"}"#,
            }),
            json!({
                "pubkey": PK_VALID_B,
                "content": r#"{"display_name":"Alice"}"#,
            }),
        ];

        // Simulate the single-parse pipeline from resolve_content_mentions.
        let mut name_to_pubkeys: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        let mut display_names: Vec<String> = Vec::new();
        for e in &profile_events {
            let pubkey = e.get("pubkey").unwrap().as_str().unwrap();
            let content_json = e.get("content").unwrap().as_str().unwrap();
            let v: serde_json::Value = serde_json::from_str(content_json).unwrap();
            let name = v
                .get("display_name")
                .or_else(|| v.get("name"))
                .and_then(|n| n.as_str())
                .filter(|n| !n.is_empty())
                .unwrap();
            let lower = name.to_ascii_lowercase();
            name_to_pubkeys
                .entry(lower)
                .or_default()
                .push(pubkey.to_string());
            display_names.push(name.to_string());
        }

        let known_refs: Vec<&str> = display_names.iter().map(|s| s.as_str()).collect();
        let names = extract_at_mentions_with_known("hey @Ada Quill and @alice!", &known_refs);
        assert_eq!(names, vec!["ada quill", "alice"]);

        let resolved: Vec<String> = names
            .iter()
            .flat_map(|n| name_to_pubkeys.get(n).into_iter().flatten())
            .cloned()
            .collect();
        assert_eq!(resolved, vec![PK_VALID_A, PK_VALID_B]);
    }

    #[test]
    fn cli_pipeline_returns_empty_when_no_at_names() {
        // Sanity: no `@names` in body → no profile match attempt needed.
        let names = extract_at_names("plain message, no mentions");
        assert!(names.is_empty());
    }

    #[test]
    fn parse_member_pubkeys_ignores_non_p_tags() {
        let event = json!({
            "tags": [
                ["d", "channel-id"],
                ["p", PK_VALID_A],
                ["h", "channel-id"],
                ["e", "some-event"],
                ["p", PK_VALID_B, "wss://relay", "member"],
            ],
        });
        assert_eq!(parse_member_pubkeys(&event), vec![PK_VALID_A, PK_VALID_B]);
    }

    #[test]
    fn parse_member_pubkeys_handles_malformed_event() {
        assert!(parse_member_pubkeys(&json!({})).is_empty());
        assert!(parse_member_pubkeys(&json!({"tags": "not an array"})).is_empty());
        assert!(parse_member_pubkeys(&json!({"tags": [["p"]]})).is_empty());
    }

    #[test]
    fn parse_member_pubkeys_filters_invalid_hex() {
        // `PublicKey::from_hex` rejects non-hex and wrong-length inputs and
        // canonicalizes hex case. (Note: it accepts any 64-char x-only hex
        // whose integer value is in field; it does not verify the point is
        // actually on the curve — same as MCP's behavior.)
        let pk_uppercase: String = PK_VALID_A.to_ascii_uppercase();
        let event = json!({
            "tags": [
                ["p", PK_VALID_A],       // valid, lowercase
                ["p", pk_uppercase],     // valid hex, canonicalized to lowercase
                ["p", "too-short"],      // length fail
                ["p", "z".repeat(64)],   // non-hex chars
                ["p", "a".repeat(63)],   // off-by-one length
            ],
        });
        // The canonicalized duplicate counts once.
        assert_eq!(parse_member_pubkeys(&event), vec![PK_VALID_A]);
    }

    #[test]
    fn explicit_mentions_accept_hex_and_npub_and_deduplicate() {
        use nostr::ToBech32;
        let npub = nostr::PublicKey::from_hex(PK_VALID_A)
            .unwrap()
            .to_bech32()
            .unwrap();
        assert_eq!(
            normalize_explicit_mentions(&[PK_VALID_A.into(), npub]).unwrap(),
            vec![PK_VALID_A]
        );
        assert!(normalize_explicit_mentions(&["not-a-key".into()]).is_err());
    }

    fn npub(hex: &str) -> String {
        nostr::ToBech32::to_bech32(&PublicKey::from_hex(hex).unwrap()).unwrap()
    }

    #[test]
    fn combined_mention_union_errors_instead_of_truncating() {
        let explicit: Vec<String> = (0..50).map(|i| format!("explicit-{i}")).collect();
        assert!(merge_message_mentions(&explicit, &[], &["resolved-bob".into()]).is_err());

        let mut with_duplicate = explicit.clone();
        with_duplicate.push(explicit[0].clone());
        assert_eq!(
            merge_message_mentions(&with_duplicate, &[explicit[1].clone()], &[])
                .unwrap()
                .len(),
            50
        );
    }

    #[test]
    fn membership_preflight_lists_only_missing_mentions() {
        assert_eq!(
            missing_members(
                &[PK_VALID_A.into(), PK_VALID_B.into()],
                &[PK_VALID_A.into()]
            ),
            vec![PK_VALID_B]
        );
    }

    #[test]
    fn mention_evidence_comes_from_signed_event_tags() {
        use nostr::{EventBuilder, Keys, Tag};
        let event = EventBuilder::text_note("hello")
            .tags(vec![Tag::parse(["p", PK_VALID_A]).unwrap()])
            .sign_with_keys(&Keys::generate())
            .unwrap();
        assert_eq!(event_mention_pubkeys(&event), vec![PK_VALID_A]);
    }

    // ── cmd_send_message — emoji-tag binding seam ─────────────────────────
    //
    // These tests drive `cmd_send_message` through a minimal fake relay
    // serving `/query` (emoji palette) and `/events` (event submission).
    //
    // Content with no `@` and no explicit mentions bypasses member-resolution
    // relay calls, so the only relay traffic is:
    //   1. POST /query  — emoji palette fetch (when content has `:`)
    //   2. POST /events — signed event submission
    //
    // Removing the resolver call at messages.rs:687-691 or passing &[] at
    // :718 would cause the emoji-tag assertions below to fail.

    use axum::body::Bytes as AxumBytes;
    use axum::extract::State as AxumState;
    use axum::http::{HeaderMap as AxumHeaderMap, StatusCode as AxumStatusCode};
    use axum::routing::post as axum_post;
    use axum::Router as AxumRouter;
    use std::net::SocketAddr as StdSocketAddr;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc as StdArc;
    use tokio::net::TcpListener as TokioTcpListener;

    /// Captured body of a POST /events call.
    #[derive(Clone, Default)]
    struct CapturedEvent {
        body: String,
    }

    /// Minimal fake relay for send-path tests.
    ///
    /// - `/query` returns the given `query_body` on every call and increments
    ///   `query_count`.
    /// - `/events` returns `{"event_id":"fake","accepted":true}` and records
    ///   the raw event JSON in `captured_event`.
    async fn fake_send_relay(
        query_body: String,
    ) -> (
        String,
        StdArc<AtomicU32>,
        StdArc<std::sync::Mutex<Option<CapturedEvent>>>,
    ) {
        let query_count = StdArc::new(AtomicU32::new(0));
        let captured_event: StdArc<std::sync::Mutex<Option<CapturedEvent>>> =
            StdArc::new(std::sync::Mutex::new(None));

        type S = (
            StdArc<AtomicU32>,
            String,
            StdArc<std::sync::Mutex<Option<CapturedEvent>>>,
        );
        let state: S = (query_count.clone(), query_body, captured_event.clone());

        let app = AxumRouter::new()
            .route(
                "/query",
                axum_post(
                    |AxumState((count, body, _)): AxumState<S>,
                     _headers: AxumHeaderMap,
                     _req: AxumBytes| async move {
                        count.fetch_add(1, Ordering::Relaxed);
                        (
                            AxumStatusCode::OK,
                            [("content-type", "application/json")],
                            body,
                        )
                    },
                ),
            )
            .route(
                "/events",
                axum_post(
                    |AxumState((_, _, cap)): AxumState<S>,
                     _headers: AxumHeaderMap,
                     body: AxumBytes| async move {
                        let body_str = String::from_utf8_lossy(&body).to_string();
                        *cap.lock().unwrap() = Some(CapturedEvent { body: body_str });
                        (
                            AxumStatusCode::OK,
                            [("content-type", "application/json")],
                            r#"{"event_id":"fake0000","accepted":true}"#,
                        )
                    },
                ),
            )
            .with_state(state);

        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: StdSocketAddr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), query_count, captured_event)
    }

    /// Palette JSON with one emoji: `wave` → some URL.
    fn send_palette_response() -> String {
        serde_json::json!([{
            "created_at": 100,
            "tags": [
                ["d", "buzz:custom-emoji"],
                ["emoji", "wave", "https://cdn.example.com/wave.png"],
                ["emoji", "sweatblob", "https://cdn.example.com/sweatblob.gif"]
            ]
        }])
        .to_string()
    }

    /// A valid channel UUID used across send-path tests.
    const SEND_TEST_CHANNEL: &str = "123e4567-e89b-12d3-a456-426614174000";

    fn send_params(content: &str) -> super::SendMessageParams {
        super::SendMessageParams {
            channel_id: SEND_TEST_CHANNEL.to_string(),
            content: content.to_string(),
            kind: None,
            reply_to: None,
            broadcast: false,
            files: vec![],
            mentions: vec![],
            mention_groups: vec![],
            from_thread: None,
        }
    }

    #[tokio::test]
    async fn cmd_send_message_submits_millisecond_timestamp_for_roots_and_replies() {
        let root = "11".repeat(32);
        let parent = "22".repeat(32);
        for (reply_to, parent_tags) in [
            (None, serde_json::json!([])),
            (Some(root.clone()), serde_json::json!([])),
            (Some(parent), serde_json::json!([["e", root, "", "reply"]])),
        ] {
            let response = serde_json::json!([{ "tags": parent_tags }]).to_string();
            let (url, _, captured_event) = fake_send_relay(response).await;
            let client = BuzzClient::new(
                url,
                crate::credentials::Credentials::from_keys(Keys::generate()),
            )
            .unwrap();
            let mut params = send_params("timestamp");
            params.reply_to = reply_to;
            let before = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            cmd_send_message(&client, params).await.unwrap();
            let after = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            let captured = captured_event.lock().unwrap();
            let event: nostr::Event =
                serde_json::from_str(&captured.as_ref().unwrap().body).unwrap();
            event.verify().unwrap();
            let offsets: Vec<_> = event
                .tags
                .iter()
                .filter(|tag| tag.as_slice()[0] == "ms")
                .collect();
            assert_eq!(offsets.len(), 1);
            let offset = &offsets[0].as_slice()[1];
            let milliseconds: u32 = offset.parse().unwrap();
            assert!(milliseconds < 1000);
            assert_eq!(*offset, milliseconds.to_string());
            let timestamp =
                u128::from(event.created_at.as_secs()) * 1000 + u128::from(milliseconds);
            assert!((before.as_millis()..=after.as_millis()).contains(&timestamp));
        }
    }

    #[tokio::test]
    async fn cmd_send_message_attaches_emoji_tags_for_known_shortcodes() {
        // Content contains `:wave:` which resolves in the palette.
        // The submitted event must carry an `emoji` tag for `wave`.
        let (url, query_count, captured_event) = fake_send_relay(send_palette_response()).await;
        let client = BuzzClient::new(
            url,
            crate::credentials::Credentials::from_keys(Keys::generate()),
        )
        .unwrap();

        cmd_send_message(&client, send_params("hello :wave: everyone"))
            .await
            .unwrap();

        // Palette was queried at least once (short-circuit was NOT triggered).
        assert!(
            query_count.load(Ordering::Relaxed) >= 1,
            "palette must be queried when content has a colon"
        );

        // Submitted event must contain an emoji tag for `wave`.
        let raw = captured_event.lock().unwrap();
        let raw = raw.as_ref().expect("event must have been submitted");
        let event: serde_json::Value = serde_json::from_str(&raw.body).unwrap();
        let tags: Vec<Vec<String>> = event["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                t.as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap_or("").to_string())
                    .collect()
            })
            .collect();
        let emoji_tags: Vec<&Vec<String>> = tags
            .iter()
            .filter(|t| t.first().map(|s| s.as_str()) == Some("emoji"))
            .collect();
        assert!(
            emoji_tags
                .iter()
                .any(|t| t.get(1).map(|s| s.as_str()) == Some("wave")),
            "submitted event must have an emoji tag for `wave`, got tags: {tags:?}"
        );
        // Unknown shortcodes must not produce tags.
        assert!(
            !emoji_tags
                .iter()
                .any(|t| t.get(1).map(|s| s.as_str()) == Some("notreal")),
            "unknown shortcodes must not produce emoji tags"
        );
    }

    #[tokio::test]
    async fn cmd_send_message_skips_palette_query_when_no_colon_in_content() {
        // Content has no `:` at all — the palette query must be skipped
        // entirely (zero RTTs), and the submitted event must have no emoji tags.
        let (url, query_count, captured_event) = fake_send_relay(send_palette_response()).await;
        let client = BuzzClient::new(
            url,
            crate::credentials::Credentials::from_keys(Keys::generate()),
        )
        .unwrap();

        cmd_send_message(&client, send_params("plain message no colons"))
            .await
            .unwrap();

        assert_eq!(
            query_count.load(Ordering::Relaxed),
            0,
            "palette must NOT be queried when content has no colon"
        );

        // Submitted event must have no emoji tags.
        let raw = captured_event.lock().unwrap();
        let raw = raw.as_ref().expect("event must have been submitted");
        let event: serde_json::Value = serde_json::from_str(&raw.body).unwrap();
        let tags: Vec<Vec<String>> = event["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                t.as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap_or("").to_string())
                    .collect()
            })
            .collect();
        let emoji_tags: Vec<&Vec<String>> = tags
            .iter()
            .filter(|t| t.first().map(|s| s.as_str()) == Some("emoji"))
            .collect();
        assert!(
            emoji_tags.is_empty(),
            "no-colon content must produce no emoji tags, got: {emoji_tags:?}"
        );
    }

    #[tokio::test]
    async fn cmd_send_message_succeeds_when_palette_query_errors() {
        // Palette enrichment is decorative — a 500 from the `/query` endpoint
        // must not abort delivery; the message must still be sent with zero
        // emoji tags, and a diagnostic must be emitted to stderr.

        // Fake relay: `/query` returns 500, `/events` accepts and captures.
        let captured_event: StdArc<std::sync::Mutex<Option<CapturedEvent>>> =
            StdArc::new(std::sync::Mutex::new(None));
        let cap = captured_event.clone();
        let app = AxumRouter::new()
            .route(
                "/query",
                axum_post(|_headers: AxumHeaderMap, _req: AxumBytes| async move {
                    (
                        AxumStatusCode::INTERNAL_SERVER_ERROR,
                        [("content-type", "application/json")],
                        r#"{"error":"unavailable"}"#,
                    )
                }),
            )
            .route(
                "/events",
                axum_post(move |_headers: AxumHeaderMap, body: AxumBytes| {
                    let cap = cap.clone();
                    async move {
                        let body_str = String::from_utf8_lossy(&body).to_string();
                        *cap.lock().unwrap() = Some(CapturedEvent { body: body_str });
                        (
                            AxumStatusCode::OK,
                            [("content-type", "application/json")],
                            r#"{"event_id":"fake0001","accepted":true}"#,
                        )
                    }
                }),
            );

        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: StdSocketAddr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("http://{addr}");
        let client = BuzzClient::new(
            url,
            crate::credentials::Credentials::from_keys(Keys::generate()),
        )
        .unwrap();

        // Must not return Err — a palette failure is a soft warning.
        cmd_send_message(&client, send_params(":wave: message with emoji candidate"))
            .await
            .expect("send must succeed even when palette query returns 500");

        // Submitted event must have zero emoji tags (fallback to empty).
        let raw = captured_event.lock().unwrap();
        let raw = raw.as_ref().expect("event must have been submitted");
        let event: serde_json::Value = serde_json::from_str(&raw.body).unwrap();
        let tags: Vec<Vec<String>> = event["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                t.as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap_or("").to_string())
                    .collect()
            })
            .collect();
        let emoji_tags: Vec<&Vec<String>> = tags
            .iter()
            .filter(|t| t.first().map(|s| s.as_str()) == Some("emoji"))
            .collect();
        assert!(
            emoji_tags.is_empty(),
            "palette-error fallback must produce no emoji tags, got: {emoji_tags:?}"
        );
    }

    /// Fake relay that answers `/query` by `ids` filter from `stored` and
    /// records every `/events` body.
    async fn fake_thread_relay(
        stored: Vec<serde_json::Value>,
    ) -> (String, StdArc<std::sync::Mutex<Vec<String>>>) {
        type S = (
            Vec<serde_json::Value>,
            StdArc<std::sync::Mutex<Vec<String>>>,
        );
        let published = StdArc::new(std::sync::Mutex::new(Vec::new()));
        let app = AxumRouter::new()
            .route(
                "/query",
                axum_post(
                    |AxumState((stored, _)): AxumState<S>, body: AxumBytes| async move {
                        let filter: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let filter = filter.get(0).unwrap_or(&filter);
                        let found: Vec<_> = stored
                            .iter()
                            .filter(|e| {
                                filter["ids"]
                                    .as_array()
                                    .is_some_and(|ids| ids.contains(&e["id"]))
                            })
                            .collect();
                        (
                            AxumStatusCode::OK,
                            [("content-type", "application/json")],
                            serde_json::to_string(&found).unwrap(),
                        )
                    },
                ),
            )
            .route(
                "/events",
                axum_post(
                    |AxumState((_, published)): AxumState<S>, body: AxumBytes| async move {
                        published
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).to_string());
                        (
                            AxumStatusCode::OK,
                            [("content-type", "application/json")],
                            r#"{"event_id":"fake0000","accepted":true}"#,
                        )
                    },
                ),
            )
            .with_state((stored, published.clone()));
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: StdSocketAddr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), published)
    }

    fn stored_message(
        id: &str,
        channel: &str,
        content: &str,
        extra: &[serde_json::Value],
    ) -> serde_json::Value {
        let mut tags = vec![serde_json::json!(["h", channel])];
        tags.extend(extra.iter().cloned());
        serde_json::json!({ "id": id, "kind": 9, "content": content, "tags": tags })
    }

    #[tokio::test]
    async fn send_from_thread_publishes_a_top_level_tagged_message() {
        let root = "a".repeat(64);
        let reply = "b".repeat(64);
        let other_channel = "223e4567-e89b-12d3-a456-426614174000";
        let (url, published) = fake_thread_relay(vec![
            stored_message(
                &root,
                SEND_TEST_CHANNEL,
                "**Plan**: see [doc](https://x.io) 😀",
                &[],
            ),
            stored_message(
                &reply,
                SEND_TEST_CHANNEL,
                "reply",
                &[serde_json::json!(["e", root, "", "reply"])],
            ),
            stored_message(&"c".repeat(64), other_channel, "elsewhere", &[]),
        ])
        .await;
        let client = BuzzClient::new(
            url,
            crate::credentials::Credentials::from_keys(Keys::generate()),
        )
        .unwrap();

        let send = |from_thread: &str, kind: Option<u16>| {
            let mut params = send_params("decision: ship it");
            params.from_thread = Some(from_thread.to_string());
            params.kind = kind;
            cmd_send_message(&client, params)
        };

        for (target, kind) in [
            (reply.as_str(), None),
            ("c".repeat(64).as_str(), None),
            ("d".repeat(64).as_str(), None),
            ("not-hex", None),
            (root.as_str(), Some(45001)),
        ] {
            let err = send(target, kind).await.unwrap_err();
            let expected = match target {
                t if t == "d".repeat(64) => matches!(err, CliError::NotFound(_)),
                _ => matches!(err, CliError::Usage(_)),
            };
            assert!(expected, "{target} {kind:?}: {err}");
            if target == reply {
                assert!(err.to_string().contains(&root), "{err}");
            }
        }
        assert!(
            published.lock().unwrap().is_empty(),
            "failed checks must not publish"
        );

        send(&root.to_uppercase(), None).await.unwrap();
        let bodies = published.lock().unwrap();
        assert_eq!(bodies.len(), 1, "one send is one publish");
        let event: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(event["kind"], 9);
        assert_eq!(event["content"], "decision: ship it");
        let tags = event["tags"].as_array().unwrap();
        assert!(tags.contains(&serde_json::json!(["h", SEND_TEST_CHANNEL])));
        assert!(
            tags.contains(&serde_json::json!([
                "buzz:sent-from-thread",
                root,
                "Plan : see doc 😀"
            ])),
            "{tags:?}"
        );
        assert!(
            !tags
                .iter()
                .any(|t| matches!(t[0].as_str(), Some("e" | "broadcast"))),
            "must be top-level: {tags:?}"
        );
    }

    type Published = StdArc<std::sync::Mutex<Vec<serde_json::Value>>>;

    /// Fake relay for mention resolution: serves NIP-11 at `/`, answers
    /// `/query` with the stored events of the filter's kind (and authors, at
    /// most 128), keeps what `/events` publishes, and logs each NIP-11 read
    /// and query filter.
    async fn members_relay(
        info: serde_json::Value,
        events: Vec<serde_json::Value>,
    ) -> (String, Published, Published) {
        type S = StdArc<(
            serde_json::Value,
            Vec<serde_json::Value>,
            Published,
            Published,
        )>;
        let published = Published::default();
        let requests = Published::default();
        let app = AxumRouter::new()
            .route(
                "/",
                axum::routing::get(|AxumState(s): AxumState<S>| async move {
                    s.3.lock().unwrap().push(json!("GET /"));
                    axum::Json(s.0.clone())
                }),
            )
            .route(
                "/info",
                axum::routing::get(|AxumState(s): AxumState<S>| async move {
                    s.3.lock().unwrap().push(json!("GET /info"));
                    axum::Json(s.0.clone())
                }),
            )
            .route(
                "/query",
                axum_post(|AxumState(s): AxumState<S>, body: AxumBytes| async move {
                    let filters: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
                    s.3.lock().unwrap().push(filters[0].clone());
                    let kind = &filters[0]["kinds"][0];
                    let authors = filters[0]["authors"].as_array();
                    if authors.is_some_and(|a| a.len() > 128) {
                        return Err(AxumStatusCode::BAD_REQUEST);
                    }
                    let found: Vec<&serde_json::Value> = s
                        .1
                        .iter()
                        .filter(|e| {
                            &e["kind"] == kind && authors.is_none_or(|a| a.contains(&e["pubkey"]))
                        })
                        .collect();
                    Ok(axum::Json(json!(found)))
                }),
            )
            .route(
                "/profiles/search",
                axum_post(|AxumState(s): AxumState<S>, body: AxumBytes| async move {
                    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let query = body["query"].as_str().unwrap().to_lowercase();
                    let matches = |text: &str| {
                        text.to_lowercase()
                            .split(|c: char| !c.is_alphanumeric())
                            .any(|word| word.starts_with(&query))
                    };
                    let person = |e: &serde_json::Value| match e["kind"].as_u64() {
                        Some(0) => e["pubkey"].as_str().map(str::to_owned),
                        _ => e["tags"][0][1].as_str().map(str::to_owned),
                    };
                    let people: Vec<String> =
                        s.1.iter()
                            .filter(|e| match e["kind"].as_u64() {
                                // Stands in for a kind:0 the relay can't index.
                                Some(0) if e["tags"][0][0] == "x-unsearchable" => false,
                                Some(0) => {
                                    let content: serde_json::Value =
                                        serde_json::from_str(e["content"].as_str().unwrap())
                                            .unwrap_or_default();
                                    ["name", "display_name"]
                                        .iter()
                                        .any(|f| content[f].as_str().is_some_and(matches))
                                }
                                Some(30382) => e["tags"].as_array().unwrap().iter().any(|t| {
                                    matches!(
                                        t[0].as_str(),
                                        Some("display_name" | "username" | "full_name")
                                    ) && t[1].as_str().is_some_and(matches)
                                }),
                                _ => false,
                            })
                            .filter_map(person)
                            .collect();
                    // Each person found returns their kind:0 and kind:30382.
                    let found: Vec<&serde_json::Value> =
                        s.1.iter()
                            .filter(|e| {
                                matches!(e["kind"].as_u64(), Some(0 | 30382))
                                    && person(e).is_some_and(|p| people.contains(&p))
                            })
                            .collect();
                    axum::Json(json!(found))
                }),
            )
            .route(
                "/events",
                axum_post(|AxumState(s): AxumState<S>, body: AxumBytes| async move {
                    s.2.lock()
                        .unwrap()
                        .push(serde_json::from_slice(&body).unwrap());
                    axum::Json(json!({"event_id": "fake0000", "accepted": true}))
                }),
            )
            .with_state(StdArc::new((
                info,
                events,
                published.clone(),
                requests.clone(),
            )));
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), published, requests)
    }

    /// `--mention-group` reaches the send path through parsing and dispatch.
    /// Mutation: drop `mention_groups` from the `Send` dispatch arm → RED
    /// (the send would go out with no group check).
    #[tokio::test]
    async fn mention_group_flag_reaches_send_through_dispatch() {
        use clap::Parser;
        let authority = Keys::generate();
        let (url, published, _) = members_relay(advertising(&authority), vec![]).await;
        let client = BuzzClient::new(
            url,
            crate::credentials::Credentials::from_keys(Keys::generate()),
        )
        .unwrap();
        let cli = crate::Cli::try_parse_from([
            "buzz",
            "messages",
            "send",
            "--channel",
            SEND_TEST_CHANNEL,
            "--content",
            "hi",
            "--mention-group",
            "design",
        ])
        .unwrap();
        let crate::Cmd::Messages(cmd) = cli.command else {
            panic!("not a messages command");
        };
        let error = super::dispatch(cmd, &client, &crate::OutputFormat::Json)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("--mention-group"), "{error}");
        assert!(published.lock().unwrap().is_empty());
    }

    /// `--mention-group` adds a `g` tag per group and `@handle` to the text
    /// when it lacks one, reads people's mentions without the group's,
    /// resolves handles among mentionable groups only, and refuses a handle
    /// no current mentionable group has or several have, and a relay
    /// without `buzz-mentionable-groups`. Mutation: drop
    /// the `g` tags, the text handle, the masking, or the extension check → RED.
    #[tokio::test]
    async fn send_mentions_groups_by_handle() {
        const DESIGN: &str = "0b5e7c1a-2f3d-4e5a-8b6c-7d8e9fa0b1c2";
        let authority = Keys::generate();
        let ada = Keys::generate();
        let a = ada.public_key().to_hex();
        let group = |id: &str, tags: &[&[&str]]| {
            let mut all = vec![vec!["d", id], vec!["t", "group"]];
            all.extend(tags.iter().map(|t| t.to_vec()));
            signed(&authority, 39000, "", all)
        };
        let events = vec![
            signed(
                &authority,
                39002,
                "",
                vec![vec!["d", SEND_TEST_CHANNEL], vec!["p", &a]],
            ),
            verified_profile(&authority, &a, "aquill", "Ada Quill"),
            group(DESIGN, &[&["handle", "design"], &["mentionable"]]),
            group(
                "1c6f8d2b-3a4e-4f6b-9c7d-8e9fa0b1c2d3",
                &[&["handle", "quiet"]],
            ),
            // An unedited old group whose name-derived handle repeats
            // "design" does not make it ambiguous; two mentionable ones do.
            group(
                "3e8b0f4d-5c6a-4b8d-be9f-a0b1c2d3e4f5",
                &[&["handle", "design"]],
            ),
            // A group from before handles has none until it is edited, so
            // its name never resolves.
            group(
                "6b1e3c7a-8f9d-4eb0-a1c2-d3e4f5061728",
                &[&["name", "legacy"], &["mentionable"]],
            ),
            group(
                "4f9c1a5e-6d7b-4c9e-8fa0-b1c2d3e4f506",
                &[&["handle", "twin"], &["mentionable"]],
            ),
            group(
                "5a0d2b6f-7e8c-4daf-90b1-c2d3e4f50617",
                &[&["handle", "twin"], &["mentionable"]],
            ),
            group(
                "2d7a9e3c-4b5f-4a7c-ad8e-9fa0b1c2d3e4",
                &[
                    &["handle", "retired"],
                    &["mentionable"],
                    &["archived", "true"],
                ],
            ),
        ];
        let mut info = advertising(&authority);
        info["supported_extensions"] = json!(["buzz-groups", "buzz-mentionable-groups"]);
        let (url, published, requests) = members_relay(info, events.clone()).await;
        let client = BuzzClient::new(
            url,
            crate::credentials::Credentials::from_keys(Keys::generate()),
        )
        .unwrap();
        let send = |content: &str, groups: &[&str]| {
            let mut params = send_params(content);
            params.mention_groups = groups.iter().map(|g| g.to_string()).collect();
            super::cmd_send_message(&client, params)
        };
        let tags = |event: &serde_json::Value, key: &str| -> Vec<String> {
            event["tags"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|t| t[0] == key)
                .map(|t| t[1].as_str().unwrap().to_string())
                .collect()
        };

        send("@aquill see this", &["@Design"]).await.unwrap();
        send("@design please look", &["design", "design"])
            .await
            .unwrap();
        // An `@` right after the group mention is not a person mention.
        send("@design@aquill hi", &["design"]).await.unwrap();
        // Blanking the group keeps a list continuation's indentation, so the
        // line is not read as code and the person is still tagged.
        send("1. first\n   @design @aquill", &["design"])
            .await
            .unwrap();
        // After a closed code block the handle goes on its own line.
        send("```\ncode\n```", &["design"]).await.unwrap();
        let sent = published.lock().unwrap().clone();
        assert!(tags(&sent[2], "p").is_empty(), "{}", sent[2]);
        assert_eq!(tags(&sent[3], "g"), vec![DESIGN]);
        assert_eq!(tags(&sent[3], "p"), vec![a.clone()]);
        assert_eq!(sent[4]["content"], "```\ncode\n```\n@design");
        assert_eq!(tags(&sent[4], "g"), vec![DESIGN]);
        let lookups: Vec<serde_json::Value> = requests
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f["kinds"] == json!([39000]))
            .cloned()
            .collect();
        assert!(!lookups.is_empty());
        assert!(
            lookups.iter().all(|f| f["consistency"] == "strong"),
            "{lookups:?}"
        );
        assert_eq!(sent[0]["content"], "@aquill see this @design");
        assert_eq!(tags(&sent[0], "g"), vec![DESIGN]);
        assert_eq!(tags(&sent[0], "p"), vec![a.clone()]);
        // `@design` is the group, not an unknown member, and no `p` tag.
        assert_eq!(sent[1]["content"], "@design please look");
        assert_eq!(tags(&sent[1], "g"), vec![DESIGN]);
        assert!(tags(&sent[1], "p").is_empty());

        for (handle, refusal) in [
            ("quiet", "no mentionable group"),
            ("retired", "no mentionable group"),
            ("nobody", "no mentionable group"),
            ("twin", "more than one"),
            ("legacy", "no mentionable group"),
            ("Not A Handle", "lowercase letters"),
        ] {
            let error = send("hi", &[handle]).await.unwrap_err();
            assert!(error.to_string().contains(refusal), "{handle}: {error}");
        }
        // A person mention that would be refused is still refused.
        let error = send("@nobody hi", &["design"]).await.unwrap_err();
        assert!(matches!(error, CliError::Usage(_)), "{error:?}");
        assert_eq!(published.lock().unwrap().len(), 5);

        let (url, published, requests) = members_relay(advertising(&authority), events).await;
        let client = BuzzClient::new(
            url,
            crate::credentials::Credentials::from_keys(Keys::generate()),
        )
        .unwrap();
        let mut params = send_params("hi");
        params.mention_groups = vec!["design".into()];
        params.mentions = vec!["not-a-pubkey".into()];
        let error = super::cmd_send_message(&client, params).await.unwrap_err();
        assert!(error.to_string().contains("--mention"), "{error}");
        assert!(
            requests.lock().unwrap().is_empty(),
            "no request before local checks"
        );
        let mut params = send_params("hi");
        params.mention_groups = vec!["design".into()];
        let error = super::cmd_send_message(&client, params).await.unwrap_err();
        assert!(
            error.to_string().contains("buzz-mentionable-groups"),
            "{error}"
        );
        assert!(published.lock().unwrap().is_empty());
        assert_eq!(
            *requests.lock().unwrap(),
            vec![json!("GET /info")],
            "only the extension check, no query"
        );
    }

    fn verified_profile(
        authority: &Keys,
        subject: &str,
        username: &str,
        name: &str,
    ) -> serde_json::Value {
        verified_profile_with(authority, subject, username, name, None)
    }

    /// A verified profile that also carries a full name.
    fn verified_profile_with(
        authority: &Keys,
        subject: &str,
        username: &str,
        name: &str,
        full_name: Option<&str>,
    ) -> serde_json::Value {
        let mut tags = vec![
            vec!["d", subject],
            vec!["p", subject],
            vec!["active", "true"],
            vec!["display_name", name],
            vec!["username", username],
            vec!["issuer_label", "Example"],
            vec!["verified_at", "100"],
        ];
        tags.extend(full_name.map(|full_name| vec!["full_name", full_name]));
        signed(authority, 30382, "", tags)
    }

    fn advertising(authority: &Keys) -> serde_json::Value {
        json!({
            "self": authority.public_key().to_hex(),
            "federated_identity": {"public_profile": {"kind": 30382, "searchable": true}},
        })
    }

    /// What `messages send` publishes for each text, or why it refuses, in
    /// a channel where Ada is verified as "Ada Quill" / `aquill` (kind:0
    /// "Ada"), Bea's kind:0 also says "Ada Quill", two people say "Sam",
    /// Émile is verified as "Émile Ñuñez" / `emile` (kind:0 "types"), Finn's kind:0 says
    /// "aquill jr", Hal's says " " then "Hal", and Ida's and Jo's say
    /// "Ada Quill," and "Ada Quill please", and Kit's says "aquill please". Lu and Max are both verified as "Lu
    /// Park" beside Ned's kind:0 "Lu Park,"; Pia is verified as `asmith` and Quin
    /// as "Asmith Jones" beside Rae's and Sol's kind:0
    /// "Asmith Jones please" and "Asmith Jones,"; Tam and Uma are both verified
    /// as "Alex Smith", as `alex` and `alexsmith`; Val's kind:0 says "Lu
    /// Park" with a zero-width space, and Wu's and Xi's both say "Ada Quill
    /// now". `{X}` stands for X's hex
    /// pubkey and `{10 X}` for its first 10 characters; Gil is not a member.
    #[tokio::test]
    async fn send_tags_what_the_desktop_shows_and_refuses_the_rest() {
        let authority = Keys::generate();
        let keys: Vec<(&str, Keys)> = [
            "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "P", "Q", "R",
            "S", "T", "U", "V", "W", "X", "Y", "Z", "AA", "AB", "AC", "AD", "AE", "AF", "AG", "AH",
            "AI", "AJ", "AK",
        ]
        .into_iter()
        .map(|k| (k, Keys::generate()))
        .collect();
        let hex = |k: &str| {
            keys.iter()
                .find(|(n, _)| *n == k)
                .unwrap()
                .1
                .public_key()
                .to_hex()
        };
        let fill = |text: &str| {
            keys.iter().fold(text.to_string(), |text, (k, _)| {
                text.replace(&format!("{{{k}}}"), &hex(k))
                    .replace(&format!("{{npub {k}}}"), &npub(&hex(k)))
                    .replace(&format!("{{10 {k}}}"), &hex(k)[..10])
            })
        };
        let kind0 = |k: &str, name: &str| {
            let keys = &keys.iter().find(|(n, _)| *n == k).unwrap().1;
            let content = json!({ "display_name": " ", "name": name }).to_string();
            signed(keys, 0, &content, vec![])
        };
        // A kind:0 the relay's profile search can't find.
        let hidden_kind0 = |k: &str, name: &str| {
            let keys = &keys.iter().find(|(n, _)| *n == k).unwrap().1;
            let content = json!({ "name": name }).to_string();
            signed(keys, 0, &content, vec![vec!["x-unsearchable"]])
        };
        let members: Vec<String> = [
            "A", "B", "C", "D", "E", "F", "H", "I", "J", "K", "L", "M", "N", "P", "Q", "R", "S",
            "T", "U", "V", "W", "X", "Y", "Z", "AA", "AB", "AC", "AD", "AE", "AF", "AG", "AH",
            "AI", "AJ", "AK",
        ]
        .map(hex)
        .to_vec();
        let mut member_tags = vec![vec!["d", SEND_TEST_CHANNEL]];
        member_tags.extend(members.iter().map(|pk| vec!["p", pk.as_str()]));
        let events = vec![
            signed(&authority, 39002, "", member_tags),
            hidden_kind0("AG", "Aquill-Bot X Jr"),
            hidden_kind0("AH", "aquill sr"),
            hidden_kind0("AI", "aquill, ops"),
            hidden_kind0("AJ", "aquill/team"),
            hidden_kind0("AK", "aquill jr"),
            verified_profile(&authority, &hex("AF"), "aquill-b", "Aquill-Bot X"),
            kind0("A", "Ada"),
            kind0("B", "Ada Quill"),
            kind0("C", "Sam"),
            kind0("D", "Sam"),
            kind0("E", "types"),
            kind0("F", "aquill jr"),
            kind0("H", "Hal"),
            kind0("I", "Ada Quill,"),
            kind0("J", "Ada Quill please"),
            kind0("K", "aquill please"),
            kind0("N", "Lu Park,"),
            kind0("R", "Asmith Jones please"),
            kind0("S", "Asmith Jones,"),
            kind0("V", "Lu Park\u{200b}"),
            kind0("W", "Ada Quill now"),
            kind0("X", "Ada Quill now"),
            kind0("Y", "Asmith Kerr"),
            kind0("Z", "Yara Fox Two"),
            kind0("AA", "Yara Fox"),
            kind0("AD", &format!("Kim Lo ({})", &hex("AB")[..10])),
            verified_profile(&authority, &hex("A"), "aquill", "Ada Quill"),
            verified_profile(&authority, &hex("E"), "emile", "Émile Ñuñez"),
            verified_profile(&authority, &hex("L"), "lpark", "Lu Park"),
            verified_profile(&authority, &hex("M"), "mpark", "Lu Park"),
            verified_profile(&authority, &hex("P"), "asmith", "Pia Smith"),
            verified_profile(&authority, &hex("Q"), "qjones", "Asmith Jones"),
            verified_profile(&authority, &hex("T"), "alex", "Alex Smith"),
            verified_profile(&authority, &hex("U"), "alexsmith", "Alex Smith"),
            verified_profile(&authority, &hex("Z"), "yfox", "Yara Fox"),
            verified_profile(&authority, &hex("AB"), "klo", "Kim Lo"),
            verified_profile_with(&authority, &hex("AE"), "quin", "Quin", Some("Asmith Kerr")),
            verified_profile(&authority, &hex("AC"), "klo", "Kim Park"),
        ];
        let (url, published, _) = members_relay(advertising(&authority), events).await;
        let client = BuzzClient::new(
            url,
            crate::credentials::Credentials::from_keys(Keys::generate()),
        )
        .unwrap();

        // (text, --mention, the p-tags published or a piece of the refusal)
        type Case<'a> = (&'a str, &'a [&'a str], Result<&'a [&'a str], &'a str>);
        let cases: &[Case<'_>] = &[
            ("hi @aquill", &[], Ok(&["A"])),
            ("hi @AQUILL.", &[], Ok(&["A"])),
            ("hi @Émile Ñuñez!", &[], Ok(&["E"])),
            (
                "hi @ÉMILE ÑUÑEZ",
                &[],
                Err("'@ÉMILE' would not show as a tag; write @emile"),
            ),
            ("plain text, a@b.test", &[], Ok(&[])),
            ("@Sam hi", &["C"], Ok(&["C"])),
            ("@Sam ({C}) and @sam ({D})", &[], Ok(&["C", "D"])),
            ("@aquill see @types/node", &["A"], Ok(&["A"])),
            ("no at-names here", &["A"], Ok(&["A"])),
            ("hey @Bill nostr:{npub A}", &["A"], Ok(&["A"])),
            ("    nostr:{npub C}", &[], Ok(&[])),
            ("~~~\nnostr:{npub C}\n~~~", &[], Ok(&[])),
            ("see ``nostr:{npub C}``", &[], Ok(&[])),
            ("see [it](nostr:{npub C})", &[], Ok(&["C"])),
            ("Plan:\n- step one\n    - [Ada](nostr:{npub C}) to review", &[], Ok(&["C"])),
            ("Hey team,\n    [Ada](nostr:{npub C}) please look", &[], Ok(&["C"])),
            ("1. Review\n\t- cc [Ada](nostr:{npub C})", &[], Ok(&["C"])),
            ("it's 5` long, cc [Ada](nostr:{npub C})", &[], Ok(&["C"])),
            ("it's 5` long\n\ncc [Ada](nostr:{npub C}) and `y`", &[], Ok(&["C"])),
            ("it's 5` long\r\n\r\ncc [Ada](nostr:{npub C}) and `y`", &[], Ok(&["C"])),
            ("it's 5` long\n   \ncc [Ada](nostr:{npub C}) and `y`", &[], Ok(&["C"])),
            ("see ~~~ [Ada](nostr:{npub C}) ~~~", &[], Ok(&["C"])),
            ("a ` b [Ada](nostr:{npub C}) ``c``", &[], Ok(&["C"])),
            (
                "thanks @Ada",
                &[],
                Err("'@Ada' would not show as a tag; write @aquill"),
            ),
            ("@Ada and @aquill", &[], Err("'@Ada' would not show")),
            ("hi @Ada Quill", &[], Ok(&["A"])),
            ("hi @Ada Quill ({10 B})", &[], Ok(&["B"])),
            ("@aquill jr", &[], Ok(&["A"])),
            ("@aquill Please review", &[], Ok(&["A"])),
            ("@AQUILL please review", &[], Ok(&["A"])),
            ("bump @types/node", &["A"], Ok(&["A"])),
            ("@Asmith Jones please review", &[], Ok(&["Q"])),
            ("@Asmith Jones, hi", &[], Ok(&["Q"])),
            ("@lpark and @mpark", &[], Ok(&["L", "M"])),
            ("@Lu Park ({10 M}) hi", &[], Ok(&["M"])),
            ("@Lu Park\u{200b} ({10 V}) hi", &[], Ok(&["V"])),
            (
                "hi @Lu Park, there",
                &[],
                Err("'@Lu' would not show as a verified member's tag; write one of @"),
            ),
            (
                "@Ada Quill, please review",
                &[],
                Err("'@Ada' would not show as Ada Quill's tag; write @Ada Quill ({A})"),
            ),
            (
                "@Ada Quill please review",
                &[],
                Err("write @Ada Quill ({A}); to tag Ada Quill please, write @Ada Quill please ({J})"),
            ),
            (
                "@ada quill please review",
                &[],
                Err("write one of @aquill, @Ada Quill please ({J})"),
            ),
            ("@Alex Smith hi", &["U"], Ok(&["U"])),
            ("@lu park hi", &[], Err("write one of @lpark, @mpark")),
            ("@Ada Quill now", &["W"], Err("would not show as Ada Quill's tag")),
            ("hi @sam", &[], Err("write one of @Sam ({C}), @Sam ({D})")),
            (
                "hi @ADA QUILL",
                &[],
                Err("write one of @aquill, @Ada Quill ({10 B})"),
            ),
            ("@aquill check @types/node", &["A"], Ok(&["A"])),
            ("hi @\u{200b}aquill", &["A"], Err("--mention {A} has no tag")),
            ("hi @\u{200b}aquill", &[], Err("mention '@\u{200b}aquill' does not match")),
            (
                "@Alex Smith hi",
                &[],
                Err("to tag Alex Smith, write @alexsmith"),
            ),
            // Past a handle, only the longer name's verified holder binds.
            ("@Asmith Kerr hi", &[], Ok(&["AE"])),
            // A verified name at the same `@` drops the member's own kind:0 name.
            ("hi @YARA FOX TWO", &[], Err("write one of @yfox, @Yara Fox ({10 AA})")),
            // Verified members sharing a username show their names with a
            // suffix, so a kind:0 copying that label doesn't take it over.
            ("hi @Kim Lo ({10 AB})", &[], Err("names several members")),
            (
                "@asmith jones hi",
                &[],
                Err("write @Pia Smith ({P}); to tag Asmith Jones, write @qjones"),
            ),
            ("@Ada Quill please ({J}) review", &[], Ok(&["J"])),
            ("@AQUILL JR", &[], Ok(&["A"])),
            ("@Hal hi", &[], Ok(&["H"])),
            // A search can miss a qualified namesake or a longer name, so
            // only a clean verified username is read from its results.
            ("@aquill sr ({AH})", &[], Ok(&["AH"])),
            ("hi @aquill, ops ({AI})", &[], Ok(&["AI"])),
            ("hi @aquill/team ({AJ})", &[], Ok(&["AJ"])),
            ("hi @AQUILL JR ({AK})", &[], Ok(&["AK"])),
            ("@Aquill-Bot X Jr hi", &[], Err("@Aquill-Bot X Jr ({AG})")),
            ("see @aquill.dev nostr:{npub C}", &["C"], Ok(&["C"])),
            (
                "@aquill-bot hi",
                &[],
                Err("'@aquill-bot' continues the username @aquill"),
            ),
            (
                "hi @aquill.dev.",
                &[],
                Err("'@aquill.dev' continues the username @aquill"),
            ),
            (
                "hi @aquill-",
                &[],
                Err("'@aquill-' continues the username @aquill"),
            ),
            (
                "hi @Ada Quill ({B})",
                &[],
                Err("would not show as a tag; write @Ada Quill ({10 B})"),
            ),
            (
                "@Sam hi",
                &[],
                Err("names several members; write one of @Sam ("),
            ),
            (
                "@Sam ({G})",
                &[],
                Err("'@Sam ({G})' names a pubkey that is not a channel member"),
            ),
            ("@Sam ({A})", &[], Err("'@Sam' would not show as a tag")),
            (
                "hey @Bill",
                &[],
                Err("'@Bill' does not match a current channel member"),
            ),
            ("hey @Bill", &["A"], Ok(&["A"])),
            (
                "hey @Ad",
                &["A"],
                Err("--mention {A} has no tag in the text; to tag them write @aquill"),
            ),
            ("hey (@aq)", &["A"], Err("--mention {A} has no tag")),
        ];
        for (text, explicit, expected) in cases {
            published.lock().unwrap().clear();
            let mut params = send_params(&fill(text));
            params.mentions = explicit.iter().map(|k| hex(k)).collect();
            let result = cmd_send_message(&client, params).await;
            match expected {
                Ok(tagged) => {
                    result.unwrap_or_else(|e| panic!("{text}: {e}"));
                    let event = published.lock().unwrap().pop().expect(text);
                    let mut p_tags: Vec<String> = event["tags"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|t| t[0] == "p")
                        .map(|t| t[1].as_str().unwrap().to_owned())
                        .collect();
                    p_tags.sort();
                    let mut want: Vec<String> = tagged.iter().map(|k| hex(k)).collect();
                    want.sort();
                    assert_eq!(p_tags, want, "{text}");
                }
                Err(piece) => {
                    let error = result.expect_err(text).to_string();
                    assert!(error.contains(&fill(piece)), "{text}: {error}");
                    assert!(published.lock().unwrap().is_empty(), "{text}");
                }
            }
        }
    }

    /// A relay without a NIP-11 document has no verified profiles, one that
    /// advertises them but fails the check is an error, and the newest kind:0
    /// names a member.
    #[tokio::test]
    async fn content_mentions_search_only_the_written_names_when_search_can_find_them_all() {
        let authority = Keys::generate();
        let [ada, bea, cal, alice, eve] = [(); 5].map(|()| Keys::generate());
        let [a, b, c, al, e] = [&ada, &bea, &cal, &alice, &eve].map(|k| k.public_key().to_hex());
        let events = vec![
            signed(
                &authority,
                39002,
                "",
                vec![
                    vec!["d", SEND_TEST_CHANNEL],
                    vec!["p", &a],
                    vec!["p", &b],
                    vec!["p", &c],
                    vec!["p", &al],
                    vec!["p", &e],
                ],
            ),
            verified_profile(&authority, &a, "aquill", "Ada Quill"),
            signed(&bea, 0, r#"{"name":"Bea Ray"}"#, vec![]),
            signed(&cal, 0, r#"{"name":"Cal"}"#, vec![]),
            verified_profile(&authority, &al, "alovelace", "Alice"),
            signed(
                &eve,
                0,
                r#"{"name":"Alice Smith"}"#,
                vec![vec!["x-unsearchable"]],
            ),
        ];
        let (url, ..) = members_relay(advertising(&authority), events).await;
        let client = BuzzClient::new(
            url,
            crate::credentials::Credentials::from_keys(Keys::generate()),
        )
        .unwrap();
        let qualified = format!("hi @aquill ({b})");
        let all = vec![&*a, &b, &c, &al, &e];
        // Five members cost one full-load query, so one search at most.
        // (text, --mention, searched, the members loaded)
        let cases: [(&str, &[String], bool, Vec<&str>); 7] = [
            ("hi @aquill", &[], true, vec![&a]),
            ("hi @alovelace", &[], true, vec![&al]),
            // Only a verified username is trusted to read the same in full.
            (&qualified, &[], false, all.clone()),
            ("hi @Bea Ray", &[], false, all.clone()),
            // Search misses Eve, whose longer name outranks Alice's.
            ("@Alice Smith please", &[], false, all.clone()),
            ("hi @Al", &[], false, all.clone()),
            // A search plus a page of keys costs more than the full load.
            ("hi @aquill", std::slice::from_ref(&c), false, all),
        ];
        for (text, keys, searched, expected) in cases {
            let found =
                super::resolve_content_mentions(&client, SEND_TEST_CHANNEL, text, true, Some(keys))
                    .await
                    .unwrap();
            let loaded: Vec<&str> = found.members.iter().map(|m| m.pubkey.as_str()).collect();
            assert_eq!((found.searched, loaded), (searched, expected), "{text}");
        }
    }

    /// The keys a search didn't find load with their kind:0 names, 128
    /// authors per query, and searches stop where the full load is cheaper.
    #[tokio::test]
    async fn content_mentions_load_wanted_names_in_pages_and_reload_once() {
        let authority = Keys::generate();
        let ada = Keys::generate();
        let a = ada.public_key().to_hex();
        let pals: Vec<Keys> = (0..400).map(|_| Keys::generate()).collect();
        let pal_keys: Vec<String> = pals.iter().map(|k| k.public_key().to_hex()).collect();
        let mut member_tags = vec![vec!["d", SEND_TEST_CHANNEL], vec!["p", &a]];
        member_tags.extend(pal_keys.iter().map(|pk| vec!["p", pk.as_str()]));
        let mut events = vec![
            signed(&authority, 39002, "", member_tags),
            verified_profile(&authority, &a, "aquill", "Ada Quill"),
            verified_profile(&authority, &pal_keys[0], "aq2", "Ada Quill"),
            verified_profile(&authority, &pal_keys[1], "bo1", "Bo One"),
            verified_profile(&authority, &pal_keys[2], "cy2", "Cy Two"),
            verified_profile(&authority, &pal_keys[3], "di3", "Di Three"),
        ];
        events.extend(
            pals.iter()
                .enumerate()
                .map(|(n, k)| signed(k, 0, &format!(r#"{{"name":"Pal {n}"}}"#), vec![])),
        );
        let (url, _, requests) = members_relay(advertising(&authority), events).await;
        let client = BuzzClient::new(
            url,
            crate::credentials::Credentials::from_keys(Keys::generate()),
        )
        .unwrap();
        let found = super::resolve_content_mentions(
            &client,
            SEND_TEST_CHANNEL,
            "hi @aquill",
            true,
            Some(&pal_keys[..130]),
        )
        .await
        .unwrap();
        assert!(found.searched);
        for (n, pk) in pal_keys[..130].iter().enumerate() {
            let pal = found.members.iter().find(|m| &m.pubkey == pk).unwrap();
            assert_eq!(pal.kind0_name.as_deref(), Some(format!("Pal {n}").as_str()));
        }

        // Five searches cost more than the full load's four pages.
        let many = "hi @aquill @aq2 @bo1 @cy2 @di3";
        let found =
            super::resolve_content_mentions(&client, SEND_TEST_CHANNEL, many, true, Some(&[]))
                .await
                .unwrap();
        assert!(!found.searched);

        // A trusted search's refusal reloads every member without reading
        // membership or NIP-11 again: here, 50 recipients plus @aquill go
        // over the mention cap. A non-member recipient refuses without one.
        // (--mention, NIP-11 reads, membership reads, kind:0 reads)
        let not_member = Keys::generate().public_key().to_hex();
        let fifty = pal_keys[..super::MENTION_CAP].to_vec();
        for (mentions, reads) in [(fifty, (1, 1, 1 + 4)), (vec![not_member], (1, 1, 0))] {
            requests.lock().unwrap().clear();
            let mut params = send_params("hi @aquill");
            params.mentions = mentions;
            let refused = cmd_send_message(&client, params).await.is_err();
            assert!(refused, "{reads:?}");
            let requests = requests.lock().unwrap();
            let reads_of = |kind: u64| requests.iter().filter(|r| r["kinds"][0] == kind).count();
            let nip11 = requests.iter().filter(|r| *r == &json!("GET /")).count();
            assert_eq!((nip11, reads_of(39002), reads_of(0)), reads);
        }
    }

    /// A relay whose profiles aren't searchable, or a search that fills a
    /// page, loads the whole member list.
    #[tokio::test]
    async fn content_mentions_load_every_member_when_search_cannot_find_them_all() {
        let authority = Keys::generate();
        let ada = Keys::generate();
        let a = ada.public_key().to_hex();
        let crowd: Vec<_> = (0..super::super::users::SEARCH_PAGE)
            .map(|n| {
                signed(
                    &Keys::generate(),
                    0,
                    &format!(r#"{{"name":"Aquill {n}"}}"#),
                    vec![],
                )
            })
            .collect();
        let mut events = vec![
            signed(
                &authority,
                39002,
                "",
                vec![vec!["d", SEND_TEST_CHANNEL], vec!["p", &a]],
            ),
            signed(&ada, 0, r#"{"name":"Ada"}"#, vec![]),
        ];
        let mut unsearchable = advertising(&authority);
        unsearchable["federated_identity"]["public_profile"]["searchable"] = json!(false);
        events.push(verified_profile(&authority, &a, "aquill", "Ada Quill"));
        let full_page = events.iter().cloned().chain(crowd).collect();
        for (info, events) in [(unsearchable, events), (advertising(&authority), full_page)] {
            let (url, ..) = members_relay(info, events).await;
            let client = BuzzClient::new(
                url,
                crate::credentials::Credentials::from_keys(Keys::generate()),
            )
            .unwrap();
            let found = super::resolve_content_mentions(
                &client,
                SEND_TEST_CHANNEL,
                "hi @aquill",
                true,
                Some(&[]),
            )
            .await
            .unwrap();
            let loaded: Vec<&str> = found.members.iter().map(|m| m.pubkey.as_str()).collect();
            assert_eq!((found.searched, loaded), (false, vec![a.as_str()]));
        }
    }

    #[test]
    fn mention_queries_need_three_ascii_letters_or_digits_after_each_at() {
        assert_eq!(
            super::mention_queries("@Ada Quill, @aquill-bot @ADA meet", 2),
            Some(vec!["ada".to_owned(), "aquill".to_owned()])
        );
        assert_eq!(super::mention_queries("@ada @bob @cat", 2), None);
        let long_when_lowercased = format!("hi @{}", "\u{130}".repeat(60));
        for text in [
            "hi @Al",
            "hi @aquill meet @ 3pm",
            "hi @_ops",
            "hi @\u{200b}aquill",
            "@aquill @[bot]",
            "hi @Émile",
            &long_when_lowercased,
        ] {
            assert_eq!(super::mention_queries(text, 8), None, "{text}");
        }
    }

    #[tokio::test]
    async fn content_mentions_follow_one_nip11_policy_and_the_newest_kind0() {
        let ada = Keys::generate();
        let authority = Keys::generate();
        let hex = ada.public_key().to_hex();
        let old = nostr::EventBuilder::new(nostr::Kind::Metadata, r#"{"name":"Old"}"#)
            .custom_created_at(nostr::Timestamp::from(100))
            .sign_with_keys(&ada)
            .unwrap();
        let events = vec![
            signed(
                &authority,
                39002,
                "",
                vec![vec!["d", SEND_TEST_CHANNEL], vec!["p", &hex]],
            ),
            serde_json::to_value(old).unwrap(),
            signed(&ada, 0, r#"{"display_name":"","name":"Ada"}"#, vec![]),
            verified_profile(&authority, &hex, "aquill", "Ada Quill"),
        ];
        let broken =
            json!({"self": "not-a-key", "federated_identity": {"public_profile": {"kind": 30382}}});
        for (info, verified) in [
            (advertising(&authority), Some(true)),
            (json!({}), Some(false)),
            (json!("not a NIP-11 document"), None),
            (broken, None),
        ] {
            let (url, ..) = members_relay(info.clone(), events.clone()).await;
            let client = BuzzClient::new(
                url,
                crate::credentials::Credentials::from_keys(Keys::generate()),
            )
            .unwrap();
            let found = super::resolve_content_mentions(
                &client,
                SEND_TEST_CHANNEL,
                "hi @aquill",
                true,
                None,
            )
            .await;
            let Some(verified) = verified else {
                assert!(found.is_err(), "{info}");
                continue;
            };
            let found = found.unwrap();
            // The empty display_name falls back to the newest kind:0's name.
            assert_eq!(
                found.members[0].kind0_name.as_deref(),
                Some("Ada"),
                "{info}"
            );
            assert_eq!(found.members[0].verified.is_some(), verified, "{info}");
        }
    }

    fn signed(keys: &Keys, kind: u16, content: &str, tags: Vec<Vec<&str>>) -> serde_json::Value {
        let tags: Vec<nostr::Tag> = tags
            .into_iter()
            .map(|t| nostr::Tag::parse(t).unwrap())
            .collect();
        let event = nostr::EventBuilder::new(nostr::Kind::Custom(kind), content)
            .tags(tags)
            .custom_created_at(nostr::Timestamp::from(200))
            .sign_with_keys(keys)
            .unwrap();
        serde_json::to_value(event).unwrap()
    }
}

#[cfg(test)]
mod search_filter_tests {
    use super::{search_filter, CliError};
    use serde_json::json;

    const UUID: &str = "0b7f9c2e-3d4a-4b1c-8e5f-6a7b8c9d0e1f";
    const PUBKEY: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    fn deploy(until: Option<i64>, channel: Option<&str>, kinds: &[u16]) -> serde_json::Value {
        search_filter(
            Some("deploy"),
            None,
            None,
            until,
            None,
            channel,
            kinds,
            Some(20),
        )
        .unwrap()
    }

    #[test]
    fn defaults_to_the_four_message_kinds_when_no_kind_flag_is_given() {
        let f = deploy(None, None, &[]);
        assert_eq!(f["kinds"], json!([9, 40002, 45001, 45003]));
    }

    #[test]
    fn explicit_kinds_replace_the_defaults() {
        let f = deploy(None, None, &[9, 40002]);
        assert_eq!(f["kinds"], json!([9, 40002]));
    }

    #[test]
    fn channel_becomes_an_h_tag_filter() {
        let f = deploy(None, Some(UUID), &[]);
        assert_eq!(f["#h"], json!([UUID]));
    }

    #[test]
    fn no_h_key_at_all_when_channel_is_absent() {
        let f = deploy(None, None, &[]);
        assert!(f.get("#h").is_none(), "unscoped search must not send #h");
    }

    #[test]
    fn until_is_passed_through_when_present_and_absent_otherwise() {
        let with = deploy(Some(1_784_102_400), None, &[]);
        assert_eq!(with["until"], json!(1_784_102_400));
        let without = deploy(None, None, &[]);
        assert!(without.get("until").is_none());
    }

    #[test]
    fn channel_and_kinds_compose_with_the_pagination_cursor() {
        let id = "d".repeat(64);
        let f = search_filter(
            None,
            Some(PUBKEY),
            None,
            Some(200),
            Some(&id),
            Some(UUID),
            &[9],
            Some(100),
        )
        .unwrap();
        assert_eq!(
            f,
            json!({
                "kinds": [9],
                "limit": 100,
                "authors": [PUBKEY],
                "until": 200,
                "before_id": id,
                "#h": [UUID]
            })
        );
    }

    #[test]
    fn since_later_than_until_is_a_usage_error() {
        let r = search_filter(
            Some("deploy"),
            None,
            Some(300),
            Some(200),
            None,
            None,
            &[],
            None,
        );
        assert!(matches!(r, Err(CliError::Usage(_))));
        // Equal bounds are a valid one-second window.
        assert!(search_filter(
            Some("deploy"),
            None,
            Some(200),
            Some(200),
            None,
            None,
            &[],
            None
        )
        .is_ok());
    }

    #[test]
    fn malformed_channel_is_rejected_locally() {
        let r = search_filter(
            Some("deploy"),
            None,
            None,
            None,
            None,
            Some("not-a-uuid"),
            &[],
            None,
        );
        assert!(
            r.is_err(),
            "a non-UUID --channel must fail before any relay call"
        );
    }

    #[test]
    fn omitting_every_new_flag_reproduces_the_previous_filter_exactly() {
        let f = search_filter(
            Some("checkout"),
            Some(PUBKEY),
            Some(1_783_497_600),
            None,
            None,
            None,
            &[],
            None,
        )
        .unwrap();
        assert_eq!(
            f,
            json!({
                "kinds": [9, 40002, 45001, 45003],
                "limit": 20,
                "search": "checkout",
                "authors": [PUBKEY],
                "since": 1_783_497_600
            })
        );
    }
}
