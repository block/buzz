//! Pure, no-IO Slack export message converter producing canonical [`ImportMessage`]s.
//!
//! Parses standard Slack export message JSON (per-day files or pre-merged arrays),
//! converts Slack `mrkdwn` to Buzz Markdown, builds chronological flat thread
//! order with explicit orphan-root stubs, and applies a caller-chosen policy for
//! attachments whose binary content was not uploaded to Blossom.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::wire::{ImportAttachment, ImportAuthor, ImportMessage, ImportReaction};

/// Slack channel metadata entry from `channels.json` or `groups.json`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SlackChannel {
    /// Slack channel ID (e.g. `"C012345"`).
    pub id: String,
    /// Channel slug (e.g. `"engineering"`).
    pub name: String,
    /// Whether the channel is archived in Slack.
    #[serde(default)]
    pub is_archived: bool,
    /// Whether the channel came from `groups.json` (private Slack group).
    #[serde(default)]
    pub is_private: bool,
    /// Optional channel purpose block.
    #[serde(default)]
    pub purpose: Option<SlackTextValue>,
    /// Optional channel topic block.
    #[serde(default)]
    pub topic: Option<SlackTextValue>,
}

/// Wrapper for Slack's `{"value": "..."}` text objects (topic/purpose).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SlackTextValue {
    /// Text string.
    #[serde(default)]
    pub value: String,
}

/// User entry from a standard Slack export `users.json`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SlackUser {
    /// Slack user ID (e.g. `"U012345"`).
    pub id: String,
    /// Slack handle/username.
    #[serde(default)]
    pub name: Option<String>,
    /// Real name fallback.
    #[serde(default)]
    pub real_name: Option<String>,
    /// Whether this entry is a bot user.
    #[serde(default)]
    pub is_bot: bool,
    /// Nested profile metadata.
    #[serde(default)]
    pub profile: Option<SlackUserProfile>,
}

/// Subset of Slack `user.profile` fields used for display names and email lookup.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SlackUserProfile {
    /// Preferred display name.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Real name fallback.
    #[serde(default)]
    pub real_name: Option<String>,
    /// Optional email address.
    #[serde(default)]
    pub email: Option<String>,
}

impl SlackUser {
    /// Best human-readable display name for this Slack user.
    pub fn best_display_name(&self) -> String {
        let candidates = [
            self.profile
                .as_ref()
                .and_then(|p| p.display_name.as_deref()),
            self.profile.as_ref().and_then(|p| p.real_name.as_deref()),
            self.real_name.as_deref(),
            self.name.as_deref(),
        ];
        for c in candidates.into_iter().flatten() {
            let trimmed = c.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        self.id.clone()
    }

    /// Lowercased email address if present in the export.
    pub fn best_email(&self) -> Option<String> {
        self.profile
            .as_ref()
            .and_then(|p| p.email.as_deref())
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| !e.is_empty())
    }
}

/// Single Slack message object from a standard export day JSON file.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SlackMessage {
    /// Event type (usually `"message"`).
    #[serde(rename = "type", default)]
    pub msg_type: String,
    /// Optional Slack subtype (e.g. `"thread_broadcast"`, `"bot_message"`, `"channel_join"`).
    #[serde(default)]
    pub subtype: Option<String>,
    /// Slack timestamp string (`"1700000100.000200"`), unique within a channel.
    #[serde(default)]
    pub ts: String,
    /// Thread root timestamp when this message is a reply (or root with replies).
    #[serde(default)]
    pub thread_ts: Option<String>,
    /// Original message timestamp on Slack edit/delete log records
    /// (`message_changed` / `message_deleted`).
    #[serde(default)]
    pub original_ts: Option<String>,
    /// Author's Slack user ID.
    #[serde(default)]
    pub user: Option<String>,
    /// Bot ID for bot-posted messages.
    #[serde(default)]
    pub bot_id: Option<String>,
    /// Display name override for bot/webhook posts.
    #[serde(default)]
    pub username: Option<String>,
    /// Inline profile snapshot if present in export.
    #[serde(default)]
    pub user_profile: Option<SlackUserProfile>,
    /// Raw Slack `mrkdwn` message body.
    #[serde(default)]
    pub text: String,
    /// Legacy Slack message attachments (commonly used by bots, alerts, and link unfurls).
    #[serde(default)]
    pub attachments: Vec<SlackAttachment>,
    /// File attachments metadata.
    #[serde(default)]
    pub files: Vec<SlackFile>,
    /// Emoji reactions recorded on the message.
    #[serde(default)]
    pub reactions: Vec<SlackReaction>,
}

/// Legacy Slack message attachment carrying structured or fallback text.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SlackAttachment {
    /// Optional text shown above the attachment block.
    #[serde(default)]
    pub pretext: Option<String>,
    /// Optional attachment title.
    #[serde(default)]
    pub title: Option<String>,
    /// Optional attachment body text (Slack `mrkdwn`).
    #[serde(default)]
    pub text: Option<String>,
    /// Plain-text summary fallback when structured fields are absent.
    #[serde(default)]
    pub fallback: Option<String>,
}

/// Slack file attachment entry in a message.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SlackFile {
    /// Original filename.
    #[serde(default)]
    pub name: Option<String>,
    /// Human-readable title fallback.
    #[serde(default)]
    pub title: Option<String>,
    /// MIME type.
    #[serde(default)]
    pub mimetype: Option<String>,
    /// Byte size.
    #[serde(default)]
    pub size: Option<u64>,
    /// Optional pre-uploaded Blossom URL supplied by caller before conversion.
    #[serde(default)]
    pub uploaded_url: Option<String>,
    /// Optional 64-char hex SHA-256 of the pre-uploaded Blossom blob.
    #[serde(default)]
    pub uploaded_sha256: Option<String>,
}

/// Slack reaction entry on a message.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SlackReaction {
    /// Emoji shortcode (e.g. `"thumbsup"`).
    pub name: String,
    /// Reaction count.
    #[serde(default)]
    pub count: u32,
}

/// How to handle Slack attachments that do not have an uploaded Blossom URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MissingMediaPolicy {
    /// Emit a metadata-only attachment (rendered as a neutral omitted-attachment note).
    #[default]
    Placeholder,
    /// Drop attachments without an uploaded Blossom URL silently.
    Omit,
    /// Abort conversion with an error if any attachment lacks an uploaded Blossom URL.
    Fail,
}

/// Options controlling Slack -> canonical [`ImportMessage`] conversion.
#[derive(Debug, Clone, Default)]
pub struct SlackConvertOptions {
    /// Optional Unix-second upper bound (exclusive): messages with `secs >= cutoff` are skipped.
    pub cutoff_before_ts: Option<i64>,
    /// Policy for attachments without a Blossom URL.
    pub missing_media: MissingMediaPolicy,
    /// Optional map of Slack user ID -> 64-char hex Buzz pubkey (only accepted by
    /// `buzz-relay` when pushed by an allowlisted operator key).
    pub trusted_actor_pubkeys: HashMap<String, String>,
}

/// Errors produced during Slack export conversion.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SlackConvertError {
    /// An attachment lacked a Blossom URL under [`MissingMediaPolicy::Fail`].
    #[error("attachment {name:?} on message {ts:?} has no uploaded media URL")]
    MissingMedia {
        /// Slack message timestamp.
        ts: String,
        /// Attachment filename.
        name: String,
    },
    /// Converted message content exceeded the canonical protocol character limit.
    #[error("converted message {ts:?} exceeds maximum content length ({chars} > {limit} chars)")]
    MessageTooLarge {
        /// Slack message timestamp.
        ts: String,
        /// Resulting Unicode scalar count.
        chars: usize,
        /// Maximum allowed characters.
        limit: usize,
    },
    /// Selected channel contains Slack edit/delete log records (`message_changed`
    /// / `message_deleted` / `original_ts`), which cannot be imported safely
    /// without folding edits and removals into their original messages.
    #[error(
        "channel contains unsupported Slack edit/delete log record ({subtype} at ts={ts:?}); \
         export without edit/delete logs or fold edits and deletions before importing"
    )]
    UnsupportedEditDeleteLog {
        /// Observed subtype (or `"original_ts"`).
        subtype: String,
        /// Slack message timestamp.
        ts: String,
    },
}

/// Maximum UTF-8 bytes used for any resolved user or channel display name.
const MAX_DISPLAY_NAME_BYTES: usize = 128;

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Strip control characters, trim whitespace, and cap at `max_bytes` on a UTF-8
/// character boundary so wire identifier validation never rejects an entire
/// channel over one messy filename, MIME type, or bot username.
fn sanitize_identifier(raw: &str, max_bytes: usize) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c == '\t' || c == '\n' || c == '\r' {
                ' '
            } else {
                c
            }
        })
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bounded = truncate_utf8(trimmed, max_bytes).trim();
    (!bounded.is_empty()).then(|| bounded.to_string())
}

/// Sanitize an optional Slack MIME type: drop empty strings, control chars, or
/// values containing whitespace/exceeding `MAX_MIME_TYPE_CHARS`.
fn sanitize_mime_type(raw: Option<&str>) -> Option<String> {
    let s = raw?;
    let cleaned = sanitize_identifier(s, crate::wire::MAX_MIME_TYPE_CHARS)?;
    if cleaned.chars().any(char::is_whitespace) {
        return None;
    }
    Some(cleaned)
}

/// Noise subtypes skipped during historical import.
fn is_ignored_subtype(subtype: Option<&str>) -> bool {
    matches!(
        subtype,
        Some(
            "channel_join"
                | "channel_leave"
                | "channel_topic"
                | "channel_purpose"
                | "channel_name"
                | "channel_archive"
                | "channel_unarchive"
                | "channel_convert_to_private"
                | "channel_convert_to_public"
                | "channel_posting_permissions"
                | "group_join"
                | "group_leave"
                | "group_topic"
                | "group_purpose"
                | "group_name"
                | "group_archive"
                | "group_unarchive"
                | "pinned_item"
                | "unpinned_item"
                | "reminder_add"
                | "bot_add"
                | "bot_remove"
                | "tombstone"
        )
    )
}

/// Parse a Slack `ts` string (`"1700000100.000200"`) into `(unix_secs, millis 0..=999)`.
pub fn parse_slack_ts(ts: &str) -> Option<(i64, u16)> {
    let trimmed = ts.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (secs_str, frac_str) = match trimmed.split_once('.') {
        Some((s, f)) => (s, f),
        None => (trimmed, ""),
    };
    let secs: i64 = secs_str.parse().ok()?;
    if secs <= 0 {
        return None;
    }
    let ms = if frac_str.is_empty() {
        0u16
    } else {
        let mut padded = [b'0'; 3];
        for (i, b) in frac_str.bytes().take(3).enumerate() {
            if !b.is_ascii_digit() {
                return None;
            }
            padded[i] = b;
        }
        std::str::from_utf8(&padded).ok()?.parse::<u16>().ok()?
    };
    Some((secs, ms))
}

fn unescape_slack_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(tail) = after.strip_prefix("&amp;") {
            out.push('&');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&lt;") {
            out.push('<');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&gt;") {
            out.push('>');
            rest = tail;
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Convert Slack `mrkdwn` tokens (`<@U>`, `<#C|name>`, `<url|label>`, `<!here>`)
/// into Buzz Markdown without generating Nostr mention tags.
pub fn convert_mrkdwn(
    raw: &str,
    user_names: &HashMap<String, String>,
    channel_names: &HashMap<String, String>,
) -> String {
    convert_mrkdwn_bounded(raw, user_names, channel_names, usize::MAX).unwrap_or_default()
}

fn convert_mrkdwn_bounded(
    raw: &str,
    user_names: &HashMap<String, String>,
    channel_names: &HashMap<String, String>,
    max_chars: usize,
) -> Result<String, usize> {
    let mut out = String::with_capacity(raw.len().min(64 * 1024));
    let mut verbatim_url_ranges: Vec<std::ops::Range<usize>> = Vec::new();
    let mut char_count = 0usize;
    let mut rest = raw;

    let mut push_checked = |out: &mut String, piece: &str| -> Result<(), usize> {
        let next_chars = char_count.saturating_add(piece.chars().count());
        if next_chars > max_chars {
            return Err(next_chars);
        }
        out.push_str(piece);
        char_count = next_chars;
        Ok(())
    };

    while let Some(open) = rest.find('<') {
        push_checked(&mut out, &unescape_slack_entities(&rest[..open]))?;
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('>') else {
            push_checked(&mut out, &unescape_slack_entities(&rest[open..]))?;
            rest = "";
            break;
        };
        let token = &after_open[..close];
        rest = &after_open[close + 1..];

        if let Some(user_part) = token.strip_prefix('@') {
            let (uid, fallback) = user_part.split_once('|').unwrap_or((user_part, ""));
            let display = user_names
                .get(uid)
                .map(String::as_str)
                .or_else(|| (!fallback.is_empty()).then_some(fallback))
                .unwrap_or(uid);
            push_checked(&mut out, "@")?;
            push_checked(&mut out, truncate_utf8(display, MAX_DISPLAY_NAME_BYTES))?;
        } else if let Some(chan_part) = token.strip_prefix('#') {
            let (cid, _fallback) = chan_part.split_once('|').unwrap_or((chan_part, ""));
            // Only expand channel IDs explicitly present in the public
            // `channel_names` map; never fall back to Slack's embedded `|label`
            // or raw channel ID, which could leak private channel names/IDs
            // into open Buzz channels.
            if let Some(name) = channel_names
                .get(cid)
                .map(String::as_str)
                .filter(|s| !s.is_empty())
            {
                push_checked(&mut out, "#")?;
                push_checked(&mut out, truncate_utf8(name, MAX_DISPLAY_NAME_BYTES))?;
            } else {
                push_checked(&mut out, "#channel")?;
            }
        } else if let Some(special) = token.strip_prefix('!') {
            let (cmd, label) = special.split_once('|').unwrap_or((special, ""));
            match cmd {
                "here" => push_checked(&mut out, "@here")?,
                "channel" => push_checked(&mut out, "@channel")?,
                "everyone" => push_checked(&mut out, "@everyone")?,
                _ if !label.is_empty() => {
                    let clean_label = unescape_slack_entities(label);
                    push_checked(
                        &mut out,
                        truncate_utf8(&clean_label, MAX_DISPLAY_NAME_BYTES),
                    )?;
                }
                _ => {
                    push_checked(&mut out, "@")?;
                    push_checked(&mut out, truncate_utf8(cmd, MAX_DISPLAY_NAME_BYTES))?;
                }
            }
        } else if token.starts_with("http://")
            || token.starts_with("https://")
            || token.starts_with("mailto:")
        {
            if let Some((url, label)) = token.split_once('|') {
                let clean_url = unescape_slack_entities(url);
                let clean_label = unescape_slack_entities(label);
                if clean_label.is_empty() || clean_label == clean_url {
                    let url_start = out.len();
                    push_checked(&mut out, &clean_url)?;
                    verbatim_url_ranges.push(url_start..out.len());
                } else {
                    push_checked(&mut out, "[")?;
                    push_checked(&mut out, &clean_label)?;
                    push_checked(&mut out, "](")?;
                    let url_start = out.len();
                    push_checked(&mut out, &clean_url)?;
                    verbatim_url_ranges.push(url_start..out.len());
                    push_checked(&mut out, ")")?;
                }
            } else {
                let url_start = out.len();
                push_checked(&mut out, &unescape_slack_entities(token))?;
                verbatim_url_ranges.push(url_start..out.len());
            }
        } else {
            push_checked(&mut out, "<")?;
            push_checked(&mut out, &unescape_slack_entities(token))?;
            push_checked(&mut out, ">")?;
        }
    }

    push_checked(&mut out, &unescape_slack_entities(rest))?;
    let styled = convert_slack_emphasis(&out, &verbatim_url_ranges);
    let styled_chars = styled.chars().count();
    if styled_chars > max_chars {
        return Err(styled_chars);
    }
    Ok(styled)
}

/// Translate Slack `*bold*` -> `**bold**` and `~strike~` -> `~~strike~~` in
/// prose and link labels while preserving fenced code blocks (`` ```...``` ``),
/// inline code spans (`` `...` ``), and URL destinations verbatim.
fn convert_slack_emphasis(text: &str, verbatim_url_ranges: &[std::ops::Range<usize>]) -> String {
    if !text.contains('*') && !text.contains('~') {
        return text.to_string();
    }
    let char_indices: Vec<(usize, char)> = text.char_indices().collect();
    let n = char_indices.len();
    let chars: Vec<char> = char_indices.iter().map(|(_, c)| *c).collect();
    let mut protected = vec![false; n];

    // 1. Mark emitted Slack URL destinations (exact byte ranges) as verbatim.
    let mut range_idx = 0usize;
    for (ci, (byte_pos, _)) in char_indices.iter().enumerate() {
        while range_idx < verbatim_url_ranges.len()
            && *byte_pos >= verbatim_url_ranges[range_idx].end
        {
            range_idx += 1;
        }
        if let Some(r) = verbatim_url_ranges.get(range_idx) {
            if *byte_pos >= r.start && *byte_pos < r.end {
                protected[ci] = true;
            }
        }
    }

    // 2. Mark fenced code blocks, inline code spans, and bare prose URLs.
    let mut i = 0usize;
    while i < n {
        if protected[i] {
            i += 1;
            continue;
        }
        let byte_pos = char_indices[i].0;
        if i + 2 < n
            && chars[i] == '`'
            && chars[i + 1] == '`'
            && chars[i + 2] == '`'
            && !protected[i + 1]
            && !protected[i + 2]
        {
            let start = i;
            i += 3;
            while i + 2 < n {
                if !protected[i]
                    && !protected[i + 1]
                    && !protected[i + 2]
                    && chars[i] == '`'
                    && chars[i + 1] == '`'
                    && chars[i + 2] == '`'
                {
                    i += 3;
                    break;
                }
                i += 1;
            }
            if i + 2 >= n && !(i >= 3 && chars[i - 3..i] == ['`', '`', '`']) {
                i = n;
            }
            for flag in &mut protected[start..i] {
                *flag = true;
            }
        } else if chars[i] == '`' {
            let start = i;
            i += 1;
            while i < n {
                if !protected[i] && chars[i] == '`' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            for flag in &mut protected[start..i] {
                *flag = true;
            }
        } else if text[byte_pos..].starts_with("http://")
            || text[byte_pos..].starts_with("https://")
            || text[byte_pos..].starts_with("mailto:")
        {
            while i < n && !chars[i].is_whitespace() && !matches!(chars[i], ')' | '>' | ']' | '"') {
                protected[i] = true;
                i += 1;
            }
        } else {
            i += 1;
        }
    }

    convert_inline_emphasis(&chars, &protected, text.len())
}

fn is_emphasis_boundary(ch: Option<char>) -> bool {
    match ch {
        None => true,
        Some(c) => !c.is_alphanumeric(),
    }
}

fn convert_inline_emphasis(chars: &[char], protected: &[bool], capacity_hint: usize) -> String {
    let n = chars.len();
    let mut out = String::with_capacity(capacity_hint + 16);
    let mut i = 0usize;
    while i < n {
        let c = chars[i];
        if !protected[i]
            && (c == '*' || c == '~')
            && (i == 0 || chars[i - 1] != c)
            && (i + 1 < n && chars[i + 1] != c && !chars[i + 1].is_whitespace())
            && is_emphasis_boundary(i.checked_sub(1).and_then(|p| chars.get(p).copied()))
        {
            // Look for matching single unprotected closing delimiter on the same line.
            let mut j = i + 1;
            let mut matched = None;
            while j < n {
                if chars[j] == '\n' {
                    break;
                }
                if !protected[j] && chars[j] == c {
                    let prev_ok = !chars[j - 1].is_whitespace();
                    let next_is_same = j + 1 < n && chars[j + 1] == c;
                    let after_ok = is_emphasis_boundary(chars.get(j + 1).copied());
                    if prev_ok && !next_is_same && after_ok {
                        matched = Some(j);
                        break;
                    }
                    break;
                }
                j += 1;
            }
            if let Some(end) = matched {
                out.push(c);
                out.push(c);
                for ch in &chars[i + 1..end] {
                    out.push(*ch);
                }
                out.push(c);
                out.push(c);
                i = end + 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

fn resolve_author(
    msg: &SlackMessage,
    user_names: &HashMap<String, String>,
    trusted_actor_pubkeys: &HashMap<String, String>,
) -> ImportAuthor {
    if let Some(ref uid) = msg.user {
        let display_name = user_names
            .get(uid)
            .cloned()
            .or_else(|| {
                msg.user_profile.as_ref().and_then(|p| {
                    p.display_name
                        .as_deref()
                        .or(p.real_name.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
            })
            .unwrap_or_else(|| uid.clone());
        return ImportAuthor {
            source_id: uid.clone(),
            display_name,
            trusted_actor_pubkey: trusted_actor_pubkeys.get(uid).cloned(),
        };
    }

    let source_id = msg
        .bot_id
        .as_deref()
        .map(|b| format!("bot:{b}"))
        .unwrap_or_else(|| "unknown".to_string());
    let display_name = msg
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| source_id.clone());
    ImportAuthor {
        source_id,
        display_name,
        trusted_actor_pubkey: None,
    }
}

/// Combine top-level `text` and any textual Slack `attachments[]` (`pretext`,
/// `title`, `text`, or `fallback` when structured fields are absent) through
/// `convert_mrkdwn_bounded`, enforcing `max_chars` across the combined body.
fn render_slack_message_content(
    msg: &SlackMessage,
    user_names: &HashMap<String, String>,
    channel_names: &HashMap<String, String>,
    max_chars: usize,
) -> Result<String, usize> {
    let mut out = convert_mrkdwn_bounded(&msg.text, user_names, channel_names, max_chars)?;
    let mut used_chars = out.chars().count();

    let mut append_piece = |sep: &str, raw: &str| -> Result<(), usize> {
        let sep_chars = if out.trim().is_empty() {
            0
        } else {
            sep.chars().count()
        };
        if used_chars.saturating_add(sep_chars) > max_chars {
            return Err(used_chars.saturating_add(sep_chars));
        }
        let remaining = max_chars - used_chars - sep_chars;
        let converted = convert_mrkdwn_bounded(raw, user_names, channel_names, remaining).map_err(
            |piece_chars| {
                used_chars
                    .saturating_add(sep_chars)
                    .saturating_add(piece_chars)
            },
        )?;
        let trimmed = converted.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if out.trim().is_empty() {
            out.clear();
            used_chars = 0;
        } else {
            out.push_str(sep);
            used_chars = used_chars.saturating_add(sep_chars);
        }
        out.push_str(trimmed);
        used_chars = used_chars.saturating_add(trimmed.chars().count());
        Ok(())
    };

    for att in &msg.attachments {
        let structured: Vec<&str> = [
            att.pretext.as_deref(),
            att.title.as_deref(),
            att.text.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

        if !structured.is_empty() {
            for (idx, part) in structured.into_iter().enumerate() {
                let sep = if idx == 0 { "\n\n" } else { "\n" };
                append_piece(sep, part)?;
            }
        } else if let Some(fallback) = att
            .fallback
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            append_piece("\n\n", fallback)?;
        }
    }

    Ok(out)
}

/// Convert raw Slack export messages into chronologically ordered canonical
/// [`ImportMessage`]s ready to batch-stream to `/buzz/v1/imports/jobs/{id}/batches`.
///
/// Guarantees:
/// - Parents always precede their replies (including explicit synthetic stubs
///   for orphan threads whose starter predates or is missing from the export).
/// - Deterministic ordering by `(secs, ms, ts)` even for same-millisecond posts.
pub fn convert_slack_messages(
    messages: Vec<SlackMessage>,
    user_names: &HashMap<String, String>,
    channel_names: &HashMap<String, String>,
    options: &SlackConvertOptions,
) -> Result<Vec<ImportMessage>, SlackConvertError> {
    let mut parsed: Vec<(i64, u16, SlackMessage)> = Vec::with_capacity(messages.len());
    let mut seen_ts: HashSet<String> = HashSet::with_capacity(messages.len());

    for msg in messages {
        if !msg.msg_type.is_empty() && msg.msg_type != "message" {
            continue;
        }
        if matches!(
            msg.subtype.as_deref(),
            Some("message_changed" | "message_deleted")
        ) || msg.original_ts.is_some()
        {
            return Err(SlackConvertError::UnsupportedEditDeleteLog {
                subtype: msg
                    .subtype
                    .clone()
                    .unwrap_or_else(|| "original_ts".to_string()),
                ts: msg.ts.clone(),
            });
        }
        if is_ignored_subtype(msg.subtype.as_deref()) {
            continue;
        }
        let clean_ts = msg.ts.trim().to_string();
        let Some((secs, ms)) = parse_slack_ts(&clean_ts) else {
            continue;
        };
        if let Some(cutoff) = options.cutoff_before_ts {
            if secs >= cutoff {
                continue;
            }
        }
        if !seen_ts.insert(clean_ts.clone()) {
            continue;
        }
        let mut normalized = msg;
        normalized.ts = clean_ts;
        normalized.thread_ts = normalized
            .thread_ts
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        parsed.push((secs, ms, normalized));
    }

    parsed.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.ts.cmp(&b.2.ts)));

    let mut combined: Vec<(i64, u16, u8, String, ImportMessage)> = Vec::with_capacity(parsed.len());
    let mut retained_ts: HashSet<String> = HashSet::with_capacity(parsed.len());

    // Convert and filter retained messages FIRST so orphan-stub synthesis sees
    // the exact retained message set (including file-only roots dropped under
    // MissingMediaPolicy::Omit).
    for (secs, ms, msg) in parsed {
        let content = render_slack_message_content(
            &msg,
            user_names,
            channel_names,
            crate::wire::MAX_WIRE_CONTENT_CHARS,
        )
        .map_err(|chars| SlackConvertError::MessageTooLarge {
            ts: msg.ts.clone(),
            chars,
            limit: crate::wire::MAX_WIRE_CONTENT_CHARS,
        })?;

        let mut attachments = Vec::new();
        for file in &msg.files {
            let name = file
                .name
                .as_deref()
                .and_then(|s| sanitize_identifier(s, 256))
                .or_else(|| {
                    file.title
                        .as_deref()
                        .and_then(|s| sanitize_identifier(s, 256))
                })
                .unwrap_or_else(|| "attachment".to_string());
            let mime_type = sanitize_mime_type(file.mimetype.as_deref());
            if let Some(ref url) = file.uploaded_url {
                attachments.push(ImportAttachment {
                    name,
                    url: Some(url.clone()),
                    sha256: file.uploaded_sha256.clone(),
                    mime_type,
                    size: file.size,
                });
            } else {
                match options.missing_media {
                    MissingMediaPolicy::Placeholder => attachments.push(ImportAttachment {
                        name,
                        url: None,
                        sha256: None,
                        mime_type,
                        size: file.size,
                    }),
                    MissingMediaPolicy::Omit => {}
                    MissingMediaPolicy::Fail => {
                        return Err(SlackConvertError::MissingMedia {
                            ts: msg.ts.clone(),
                            name,
                        });
                    }
                }
            }
        }

        let reactions: Vec<ImportReaction> = msg
            .reactions
            .iter()
            .filter_map(|r| {
                if r.count == 0 {
                    return None;
                }
                let name = sanitize_identifier(&r.name, 64)?;
                Some(ImportReaction {
                    name,
                    count: r.count,
                })
            })
            .collect();

        if content.trim().is_empty() && attachments.is_empty() && reactions.is_empty() {
            continue;
        }

        let parent_source_message_id = msg.thread_ts.as_ref().filter(|t| *t != &msg.ts).cloned();
        let priority = if parent_source_message_id.is_some() {
            1
        } else {
            0
        };
        let broadcast = msg.subtype.as_deref() == Some("thread_broadcast");
        let mut author = resolve_author(&msg, user_names, &options.trusted_actor_pubkeys);
        author.source_id =
            sanitize_identifier(&author.source_id, 128).unwrap_or_else(|| "unknown".to_string());
        author.display_name = sanitize_identifier(&author.display_name, MAX_DISPLAY_NAME_BYTES)
            .unwrap_or_else(|| author.source_id.clone());
        let source_message_id = msg.ts.clone();
        retained_ts.insert(source_message_id.clone());

        combined.push((
            secs,
            ms,
            priority,
            source_message_id.clone(),
            ImportMessage {
                source_message_id,
                created_at: secs,
                created_at_ms: Some(ms),
                author,
                content,
                parent_source_message_id,
                broadcast,
                attachments,
                reactions,
                is_synthetic_stub: false,
            },
        ));
    }

    // Synthesize explicit stubs for any retained reply whose thread root is
    // absent from the retained message set (predating export or omitted).
    let mut orphan_stubs: Vec<(i64, u16, u8, String, ImportMessage)> = Vec::new();
    let mut seen_stubs: HashSet<String> = HashSet::new();
    for (reply_secs, _, _, _, item) in &combined {
        if let Some(ref parent_ts) = item.parent_source_message_id {
            if !retained_ts.contains(parent_ts) && seen_stubs.insert(parent_ts.clone()) {
                let (stub_secs, stub_ms) =
                    parse_slack_ts(parent_ts).unwrap_or((reply_secs.saturating_sub(1).max(1), 0));
                orphan_stubs.push((
                    stub_secs,
                    stub_ms,
                    0,
                    parent_ts.clone(),
                    ImportMessage {
                        source_message_id: parent_ts.clone(),
                        created_at: stub_secs,
                        created_at_ms: Some(stub_ms),
                        author: ImportAuthor {
                            source_id: "system:orphan-stub".to_string(),
                            display_name: "Imported Thread".to_string(),
                            trusted_actor_pubkey: None,
                        },
                        content: "_[Original thread starter unavailable in export]_".to_string(),
                        parent_source_message_id: None,
                        broadcast: false,
                        attachments: Vec::new(),
                        reactions: Vec::new(),
                        is_synthetic_stub: true,
                    },
                ));
            }
        }
    }
    combined.extend(orphan_stubs);

    combined.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
            .then(a.3.cmp(&b.3))
    });

    Ok(combined.into_iter().map(|(_, _, _, _, m)| m).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_slack_timestamps_with_milliseconds() {
        assert_eq!(
            parse_slack_ts("1700000100.123456"),
            Some((1_700_000_100, 123))
        );
        assert_eq!(parse_slack_ts("1700000100.5"), Some((1_700_000_100, 500)));
        assert_eq!(parse_slack_ts("1700000100"), Some((1_700_000_100, 0)));
        assert_eq!(parse_slack_ts("0.000"), None);
        assert_eq!(parse_slack_ts("bad"), None);
    }

    #[test]
    fn converts_mrkdwn_tokens_cleanly() {
        let mut users = HashMap::new();
        users.insert("U1".to_string(), "Alice Example".to_string());
        let mut channels = HashMap::new();
        channels.insert("C1".to_string(), "engineering".to_string());

        let converted = convert_mrkdwn(
            "Hi <@U1> check <#C1|eng> &amp; <https://example.org|the doc> <!here> &lt;ok&gt;",
            &users,
            &channels,
        );
        assert_eq!(
            converted,
            "Hi @Alice Example check #engineering & [the doc](https://example.org) @here <ok>"
        );
    }

    #[test]
    fn redacts_unknown_channel_labels_and_avoids_double_entity_unescaping() {
        let mut channels = HashMap::new();
        channels.insert("C1".to_string(), "public-eng".to_string());

        let redacted = convert_mrkdwn(
            "See <#C1|ignored-alias>, <#G1|secret-ops>, <#C999|unknown-private>, and <#G2>",
            &HashMap::new(),
            &channels,
        );
        assert_eq!(
            redacted,
            "See #public-eng, #channel, #channel, and #channel"
        );
        assert!(!redacted.contains("secret-ops"));
        assert!(!redacted.contains("unknown-private"));
        assert!(!redacted.contains("G1"));
        assert!(!redacted.contains("C999"));
        assert!(!redacted.contains("G2"));

        // Double-encoded entities must decode in a single pass, not twice.
        let entities = convert_mrkdwn(
            "&amp;lt;b&amp;gt; &amp;amp; &lt;ok&gt; &&amp; &unknown;",
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(entities, "&lt;b&gt; &amp; <ok> && &unknown;");
    }

    #[test]
    fn builds_chronological_threads_orphan_stubs_broadcast_and_cutoff() {
        let mut users = HashMap::new();
        users.insert("U1".to_string(), "Alice".to_string());
        users.insert("U2".to_string(), "Bob".to_string());

        let msgs = vec![
            // Same-ms reply arrives before root in input to test deterministic parent-first sort
            SlackMessage {
                msg_type: "message".into(),
                subtype: Some("thread_broadcast".into()),
                ts: "1700000100.000900".into(),
                thread_ts: Some("1700000100.000100".into()),
                user: Some("U2".into()),
                bot_id: None,
                username: None,
                user_profile: None,
                text: "Broadcast reply".into(),
                files: vec![],
                reactions: vec![],
                ..Default::default()
            },
            SlackMessage {
                msg_type: "message".into(),
                subtype: None,
                ts: "1700000100.000100".into(),
                thread_ts: Some("1700000100.000100".into()),
                user: Some("U1".into()),
                bot_id: None,
                username: None,
                user_profile: None,
                text: "Root post".into(),
                files: vec![],
                reactions: vec![SlackReaction {
                    name: "rocket".into(),
                    count: 2,
                }],
                ..Default::default()
            },
            // Orphan reply whose parent is outside export window
            SlackMessage {
                msg_type: "message".into(),
                subtype: None,
                ts: "1700000200.000000".into(),
                thread_ts: Some("1699990000.000000".into()),
                user: Some("U1".into()),
                bot_id: None,
                username: None,
                user_profile: None,
                text: "Orphan reply".into(),
                files: vec![],
                reactions: vec![],
                ..Default::default()
            },
            // Noise subtype ignored
            SlackMessage {
                msg_type: "message".into(),
                subtype: Some("channel_join".into()),
                ts: "1700000050.000000".into(),
                thread_ts: None,
                user: Some("U2".into()),
                bot_id: None,
                username: None,
                user_profile: None,
                text: "joined".into(),
                files: vec![],
                reactions: vec![],
                ..Default::default()
            },
            // After cutoff -> excluded
            SlackMessage {
                msg_type: "message".into(),
                subtype: None,
                ts: "1700000500.000000".into(),
                thread_ts: None,
                user: Some("U1".into()),
                bot_id: None,
                username: None,
                user_profile: None,
                text: "Too new".into(),
                files: vec![],
                reactions: vec![],
                ..Default::default()
            },
        ];

        let opts = SlackConvertOptions {
            cutoff_before_ts: Some(1_700_000_300),
            missing_media: MissingMediaPolicy::Placeholder,
            trusted_actor_pubkeys: HashMap::new(),
        };
        let out = convert_slack_messages(msgs, &users, &HashMap::new(), &opts).unwrap();
        assert_eq!(out.len(), 4);
        assert!(out[0].is_synthetic_stub);
        assert_eq!(out[0].source_message_id, "1699990000.000000");
        assert_eq!(out[1].source_message_id, "1700000100.000100");
        assert_eq!(out[1].reactions.len(), 1);
        assert_eq!(out[2].source_message_id, "1700000100.000900");
        assert_eq!(
            out[2].parent_source_message_id.as_deref(),
            Some("1700000100.000100")
        );
        assert!(out[2].broadcast);
        assert_eq!(out[3].source_message_id, "1700000200.000000");
        assert_eq!(
            out[3].parent_source_message_id.as_deref(),
            Some("1699990000.000000")
        );
    }

    #[test]
    fn enforces_missing_media_policies() {
        let msg = SlackMessage {
            msg_type: "message".into(),
            subtype: None,
            ts: "1700000100.000000".into(),
            thread_ts: None,
            user: Some("U1".into()),
            bot_id: None,
            username: None,
            user_profile: None,
            text: "See attached".into(),
            files: vec![SlackFile {
                name: Some("spec.pdf".into()),
                title: None,
                mimetype: Some("application/pdf".into()),
                size: Some(4096),
                uploaded_url: None,
                uploaded_sha256: None,
            }],
            reactions: vec![],
            ..Default::default()
        };

        let placeholder = convert_slack_messages(
            vec![msg.clone()],
            &HashMap::new(),
            &HashMap::new(),
            &SlackConvertOptions {
                missing_media: MissingMediaPolicy::Placeholder,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(placeholder[0].attachments.len(), 1);
        assert!(placeholder[0].attachments[0].url.is_none());

        let omitted = convert_slack_messages(
            vec![msg.clone()],
            &HashMap::new(),
            &HashMap::new(),
            &SlackConvertOptions {
                missing_media: MissingMediaPolicy::Omit,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(omitted[0].attachments.is_empty());

        let failed = convert_slack_messages(
            vec![msg],
            &HashMap::new(),
            &HashMap::new(),
            &SlackConvertOptions {
                missing_media: MissingMediaPolicy::Fail,
                ..Default::default()
            },
        );
        assert!(matches!(
            failed,
            Err(SlackConvertError::MissingMedia { .. })
        ));
    }

    #[test]
    fn synthesizes_stub_when_file_only_root_is_omitted_under_missing_media_omit() {
        let root = SlackMessage {
            msg_type: "message".into(),
            subtype: None,
            ts: "1700000100.000000".into(),
            thread_ts: Some("1700000100.000000".into()),
            user: Some("U1".into()),
            bot_id: None,
            username: None,
            user_profile: None,
            text: String::new(),
            files: vec![SlackFile {
                name: Some("photo.png".into()),
                title: None,
                mimetype: Some("image/png".into()),
                size: Some(1234),
                uploaded_url: None,
                uploaded_sha256: None,
            }],
            reactions: vec![],
            ..Default::default()
        };
        let reply = SlackMessage {
            msg_type: "message".into(),
            subtype: None,
            ts: "1700000105.000000".into(),
            thread_ts: Some("1700000100.000000".into()),
            user: Some("U2".into()),
            bot_id: None,
            username: None,
            user_profile: None,
            text: "Nice photo!".into(),
            files: vec![],
            reactions: vec![],
            ..Default::default()
        };

        let out = convert_slack_messages(
            vec![root, reply],
            &HashMap::new(),
            &HashMap::new(),
            &SlackConvertOptions {
                missing_media: MissingMediaPolicy::Omit,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(out.len(), 2);
        assert!(out[0].is_synthetic_stub);
        assert_eq!(out[0].source_message_id, "1700000100.000000");
        assert_eq!(
            out[1].parent_source_message_id.as_deref(),
            Some("1700000100.000000")
        );
    }

    #[test]
    fn bounds_mention_expansion_and_display_name_size() {
        let mut users = HashMap::new();
        users.insert("U1".into(), "A".repeat(500));
        let expanded = convert_mrkdwn("hi <@U1>", &users, &HashMap::new());
        // "@..." capped at 1 + 128 bytes plus "hi ".
        assert_eq!(expanded.len(), 3 + 1 + MAX_DISPLAY_NAME_BYTES);

        let huge_msg = SlackMessage {
            msg_type: "message".into(),
            subtype: None,
            ts: "1700000100.000000".into(),
            thread_ts: None,
            user: Some("U1".into()),
            bot_id: None,
            username: None,
            user_profile: None,
            text: "<@U1>".repeat(1000),
            files: vec![],
            reactions: vec![],
            ..Default::default()
        };
        let err = convert_slack_messages(
            vec![huge_msg],
            &users,
            &HashMap::new(),
            &SlackConvertOptions::default(),
        )
        .expect_err("oversized expanded content must fail closed");
        assert!(matches!(err, SlackConvertError::MessageTooLarge { .. }));

        // Multibyte content under MAX_CONTENT_CHARS (65_536 chars, >65_536 UTF-8 bytes)
        // must be accepted because the protocol limit is in Unicode characters.
        let multibyte_msg = SlackMessage {
            msg_type: "message".into(),
            subtype: None,
            ts: "1700000101.000000".into(),
            thread_ts: None,
            user: Some("U1".into()),
            bot_id: None,
            username: None,
            user_profile: None,
            text: "é".repeat(40_000), // 40k chars, 80k UTF-8 bytes
            files: vec![],
            reactions: vec![],
            ..Default::default()
        };
        let ok = convert_slack_messages(
            vec![multibyte_msg],
            &users,
            &HashMap::new(),
            &SlackConvertOptions::default(),
        )
        .expect("40k multibyte chars is within MAX_CONTENT_CHARS");
        assert_eq!(ok[0].content.chars().count(), 40_000);
    }

    #[test]
    fn preserves_text_from_slack_attachments_when_top_level_text_is_empty() {
        let mut users = HashMap::new();
        users.insert("U1".to_string(), "Alice".to_string());

        let msgs = vec![
            // Structured attachment on a bot message with empty top-level `text`
            SlackMessage {
                msg_type: "message".into(),
                subtype: Some("bot_message".into()),
                ts: "1700000100.000000".into(),
                bot_id: Some("B1".into()),
                username: Some("CI Bot".into()),
                text: String::new(),
                attachments: vec![SlackAttachment {
                    pretext: Some("Deploy alert for <@U1>".into()),
                    title: Some("Build #42".into()),
                    text: Some("Failed in <#G1|secret-ops>".into()),
                    fallback: Some("Duplicate fallback that should not be repeated".into()),
                }],
                ..Default::default()
            },
            // Fallback-only attachment with empty top-level `text`
            SlackMessage {
                msg_type: "message".into(),
                subtype: Some("bot_message".into()),
                ts: "1700000101.000000".into(),
                bot_id: Some("B1".into()),
                text: String::new(),
                attachments: vec![SlackAttachment {
                    fallback: Some("PagerDuty incident triggered &amp; assigned".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            // Top-level text plus attachment text
            SlackMessage {
                msg_type: "message".into(),
                ts: "1700000102.000000".into(),
                user: Some("U1".into()),
                text: "Heads up:".into(),
                attachments: vec![SlackAttachment {
                    text: Some("Release 1.2 is live".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            // Empty top-level text and empty attachment fields -> still skipped
            SlackMessage {
                msg_type: "message".into(),
                ts: "1700000103.000000".into(),
                bot_id: Some("B1".into()),
                text: "   ".into(),
                attachments: vec![SlackAttachment::default()],
                ..Default::default()
            },
        ];

        let out = convert_slack_messages(
            msgs,
            &users,
            &HashMap::new(),
            &SlackConvertOptions::default(),
        )
        .unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(
            out[0].content,
            "Deploy alert for @Alice\nBuild #42\nFailed in #channel"
        );
        assert!(!out[0].content.contains("secret-ops"));
        assert!(!out[0].content.contains("Duplicate fallback"));
        assert_eq!(out[1].content, "PagerDuty incident triggered & assigned");
        assert_eq!(out[2].content, "Heads up:\n\nRelease 1.2 is live");

        // Oversized attachment text must still enforce MAX_WIRE_CONTENT_CHARS.
        let huge_att = SlackMessage {
            msg_type: "message".into(),
            ts: "1700000104.000000".into(),
            bot_id: Some("B1".into()),
            attachments: vec![SlackAttachment {
                text: Some("x".repeat(crate::wire::MAX_WIRE_CONTENT_CHARS + 1)),
                ..Default::default()
            }],
            ..Default::default()
        };
        let err = convert_slack_messages(
            vec![huge_att],
            &users,
            &HashMap::new(),
            &SlackConvertOptions::default(),
        )
        .expect_err("oversized attachment text must fail closed");
        assert!(matches!(err, SlackConvertError::MessageTooLarge { .. }));
    }

    #[test]
    fn refuses_edit_delete_logs_sanitizes_messy_metadata_and_translates_emphasis() {
        // Edit/delete log records MUST fail closed rather than republishing deleted text.
        let edit_log = SlackMessage {
            msg_type: "message".into(),
            subtype: Some("message_changed".into()),
            ts: "1700000200.000000".into(),
            original_ts: Some("1700000100.000000".into()),
            text: "edited text".into(),
            ..Default::default()
        };
        let err = convert_slack_messages(
            vec![edit_log],
            &HashMap::new(),
            &HashMap::new(),
            &SlackConvertOptions::default(),
        )
        .expect_err("message_changed edit log must fail closed");
        assert!(matches!(
            err,
            SlackConvertError::UnsupportedEditDeleteLog { .. }
        ));

        let delete_log = SlackMessage {
            msg_type: "message".into(),
            subtype: Some("message_deleted".into()),
            ts: "1700000201.000000".into(),
            original_ts: Some("1700000100.000000".into()),
            ..Default::default()
        };
        assert!(matches!(
            convert_slack_messages(
                vec![delete_log],
                &HashMap::new(),
                &HashMap::new(),
                &SlackConvertOptions::default(),
            ),
            Err(SlackConvertError::UnsupportedEditDeleteLog { .. })
        ));

        // Messy attachment filename/mimetype/bot username must sanitize cleanly and
        // pass canonical wire validation (`validate_batch_request`).
        let messy = SlackMessage {
            msg_type: "message".into(),
            ts: "1700000300.000000".into(),
            bot_id: Some("B1".into()),
            username: Some("Alert\x07Bot\nName".into()),
            text: "Check *bold* and ~strike~ keep `*code*` and ```\n*fenced*\n``` <!subteam^S1|@eng &amp; ops>"
                .into(),
            files: vec![SlackFile {
                name: Some(format!("{}\x00.pdf", "é".repeat(200))),
                title: None,
                mimetype: Some(String::new()), // empty mimetype must drop to None
                size: Some(12),
                uploaded_url: None,
                uploaded_sha256: None,
            }],
            ..Default::default()
        };
        let noise = SlackMessage {
            msg_type: "message".into(),
            subtype: Some("channel_convert_to_private".into()),
            ts: "1700000301.000000".into(),
            text: "converted channel".into(),
            ..Default::default()
        };
        let converted = convert_slack_messages(
            vec![messy, noise],
            &HashMap::new(),
            &HashMap::new(),
            &SlackConvertOptions::default(),
        )
        .expect("messy metadata sanitizes cleanly");
        assert_eq!(converted.len(), 1);
        assert_eq!(
            converted[0].content,
            "Check **bold** and ~~strike~~ keep `*code*` and ```\n*fenced*\n``` @eng & ops"
        );
        assert!(converted[0].attachments[0].mime_type.is_none());
        assert!(converted[0].attachments[0].name.len() <= 256);
        assert!(
            crate::wire::validate_batch_request(&crate::wire::CommitImportBatchRequest {
                seq: 1,
                messages: converted,
            })
            .is_ok()
        );
    }

    #[test]
    fn emphasis_conversion_preserves_link_url_destinations_verbatim() {
        let empty = HashMap::new();
        // Labeled link with paired `*` in URL destination: URL stays verbatim.
        assert_eq!(
            convert_mrkdwn(
                "<https://example.org/search?q=*error*|search logs>",
                &empty,
                &empty,
            ),
            "[search logs](https://example.org/search?q=*error*)"
        );
        // Labeled link with emphasis in label AND paired `*`/`~` in URL destination.
        assert_eq!(
            convert_mrkdwn(
                "<https://example.org/search?q=*error*&tag=~old~|search *logs* and ~old~>",
                &empty,
                &empty,
            ),
            "[search **logs** and ~~old~~](https://example.org/search?q=*error*&tag=~old~)"
        );
        // Bare Slack links with paired `*` or `~` stay verbatim.
        assert_eq!(
            convert_mrkdwn(
                "See <https://example.org/a~b~c> and <https://example.org/*foo*> for *details*",
                &empty,
                &empty,
            ),
            "See https://example.org/a~b~c and https://example.org/*foo* for **details**"
        );
        // Emphasis wrapping a link whose destination contains `*` still styles the outer text
        // while keeping the URL verbatim.
        assert_eq!(
            convert_mrkdwn(
                "*see <https://example.org/search?q=*error*|the docs>*",
                &empty,
                &empty,
            ),
            "**see [the docs](https://example.org/search?q=*error*)**"
        );
        // Plain prose URL outside `<...>` also stays verbatim.
        assert_eq!(
            convert_mrkdwn(
                "Plain https://example.org/q=*err* and ~gone~",
                &empty,
                &empty,
            ),
            "Plain https://example.org/q=*err* and ~~gone~~"
        );
    }
}
