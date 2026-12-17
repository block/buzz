//! Slack export message parsing, mrkdwn conversion, thread reconstruction,
//! and deterministic relay-signed Nostr event construction.

use std::collections::{HashMap, HashSet};

use buzz_db::channel_import::{ImportedEventItem, ImportedThreadMeta};
use chrono::{DateTime, Utc};
use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Noise subtypes skipped by default during historical channel import.
const SKIPPED_SUBTYPES: &[&str] = &[
    "channel_join",
    "channel_leave",
    "channel_archive",
    "channel_unarchive",
    "tombstone",
];

/// One Slack message object from a standard Slack export JSON array.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SlackMessage {
    /// Event type (normally `"message"`).
    #[serde(rename = "type", default)]
    pub msg_type: String,
    /// Optional Slack subtype (`"bot_message"`, `"thread_broadcast"`, `"channel_join"`, etc.).
    #[serde(default)]
    pub subtype: Option<String>,
    /// Slack timestamp string (`"<unix_secs>.<micros>"`).
    #[serde(default)]
    pub ts: String,
    /// Thread root timestamp when this message is a thread root or reply.
    #[serde(default)]
    pub thread_ts: Option<String>,
    /// Author's Slack user ID.
    #[serde(default)]
    pub user: Option<String>,
    /// Optional display username (common on bot/webhook messages).
    #[serde(default)]
    pub username: Option<String>,
    /// Optional nested `user_profile`.
    #[serde(default)]
    pub user_profile: Option<SlackInlineProfile>,
    /// Optional nested `bot_profile`.
    #[serde(default)]
    pub bot_profile: Option<SlackBotProfile>,
    /// Message text in Slack `mrkdwn` format.
    #[serde(default)]
    pub text: String,
    /// File attachment metadata (no binary payloads in cleaned exports).
    #[serde(default)]
    pub files: Vec<SlackFile>,
    /// Aggregated emoji reactions.
    #[serde(default)]
    pub reactions: Vec<SlackReaction>,
}

/// Inline user profile sometimes embedded directly in Slack export messages.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SlackInlineProfile {
    /// Preferred display name.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Real name.
    #[serde(default)]
    pub real_name: Option<String>,
    /// Handle.
    #[serde(default)]
    pub name: Option<String>,
}

/// Inline bot profile embedded in bot messages.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SlackBotProfile {
    /// Bot display name.
    #[serde(default)]
    pub name: Option<String>,
}

/// File attachment metadata inside a Slack export message.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SlackFile {
    /// Filename.
    #[serde(default)]
    pub name: Option<String>,
    /// Display title.
    #[serde(default)]
    pub title: Option<String>,
    /// File size in bytes.
    #[serde(default)]
    pub size: Option<u64>,
}

/// Aggregated emoji reaction on a Slack message.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SlackReaction {
    /// Slack shortcode (e.g. `"thumbsup"`, `"+1"`, `"tada"`).
    pub name: String,
    /// Reaction count.
    #[serde(default)]
    pub count: u32,
}

/// Lookup tables used while transforming a Slack channel's messages.
#[derive(Debug, Default)]
pub struct TransformContext {
    /// Slack user ID → display name.
    pub user_names: HashMap<String, String>,
    /// Slack user ID → verified Buzz hex pubkey (64 lowercase hex chars) when matched.
    pub user_pubkeys: HashMap<String, String>,
    /// Slack channel ID → channel name.
    pub channel_names: HashMap<String, String>,
}

/// Output of transforming a channel's Slack messages into signed Buzz events.
#[derive(Debug)]
pub struct TransformedChannel {
    /// Signed events ordered oldest → newest, ready for batched DB persistence.
    pub items: Vec<ImportedEventItem>,
    /// Number of distinct threads reconstructed.
    pub thread_count: usize,
    /// Number of synthetic stub roots emitted for replies whose parent predated the export window.
    pub orphan_roots_created: usize,
}

/// Parse a Slack `"<secs>.<micros>"` timestamp into `(unix_secs, millis_0_to_999)`.
pub fn parse_slack_ts(ts: &str) -> Option<(i64, u32)> {
    let mut parts = ts.trim().splitn(2, '.');
    let secs: i64 = parts.next()?.parse().ok()?;
    if secs < 0 {
        return None;
    }
    let frac = parts.next().unwrap_or("0");
    let padded = format!("{frac:0<3}");
    let millis: u32 = padded[..3].parse().ok().unwrap_or(0).min(999);
    Some((secs, millis))
}

/// Convert Slack `mrkdwn` syntax into plain Buzz Markdown without creating
/// notification-triggering mention tags.
pub fn convert_slack_mrkdwn(
    text: &str,
    user_names: &HashMap<String, String>,
    channel_names: &HashMap<String, String>,
) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(rel_end) = text[i + 1..].find('>') {
                let token = &text[i + 1..i + 1 + rel_end];
                if let Some(replacement) = convert_angle_token(token, user_names, channel_names) {
                    out.push_str(&replacement);
                    i = i + 1 + rel_end + 1;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn convert_angle_token(
    token: &str,
    user_names: &HashMap<String, String>,
    channel_names: &HashMap<String, String>,
) -> Option<String> {
    if let Some(rest) = token.strip_prefix('@') {
        let (uid, fallback) = match rest.split_once('|') {
            Some((id, label)) => (id, Some(label)),
            None => (rest, None),
        };
        let label = user_names
            .get(uid)
            .map(String::as_str)
            .or(fallback)
            .unwrap_or(uid);
        return Some(format!("@{label}"));
    }
    if let Some(rest) = token.strip_prefix('#') {
        let (cid, fallback) = match rest.split_once('|') {
            Some((id, label)) => (id, Some(label)),
            None => (rest, None),
        };
        let label = channel_names
            .get(cid)
            .map(String::as_str)
            .or(fallback)
            .unwrap_or(cid);
        return Some(format!("#{label}"));
    }
    if let Some(rest) = token.strip_prefix('!') {
        if let Some((_, label)) = rest.split_once('|') {
            let label = label.strip_prefix('@').unwrap_or(label);
            return Some(format!("@{label}"));
        }
        return match rest {
            "here" => Some("@here".to_string()),
            "channel" => Some("@channel".to_string()),
            "everyone" => Some("@everyone".to_string()),
            other => Some(format!("@{other}")),
        };
    }
    if token.starts_with("http://") || token.starts_with("https://") || token.starts_with("mailto:")
    {
        if let Some((url, label)) = token.split_once('|') {
            if url == label {
                return Some(url.to_string());
            }
            return Some(format!("[{label}]({url})"));
        }
        return Some(token.to_string());
    }
    None
}

fn format_byte_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else if bytes as f64 >= KB {
        format!("{:.0} KB", bytes as f64 / KB)
    } else {
        format!("{bytes} B")
    }
}

fn reaction_glyph(name: &str) -> String {
    let base = name.split("::skin-tone").next().unwrap_or(name);
    match base {
        "+1" | "thumbsup" => "👍".to_string(),
        "-1" | "thumbsdown" => "👎".to_string(),
        "tada" => "🎉".to_string(),
        "heart" => "❤️".to_string(),
        "eyes" => "👀".to_string(),
        "fire" => "🔥".to_string(),
        "rocket" => "🚀".to_string(),
        "white_check_mark" => "✅".to_string(),
        "100" => "💯".to_string(),
        "joy" => "😂".to_string(),
        "pray" => "🙏".to_string(),
        "clap" => "👏".to_string(),
        "thinking_face" => "🤔".to_string(),
        "wave" => "👋".to_string(),
        "sparkles" => "✨".to_string(),
        other => format!(":{other}:"),
    }
}

fn resolve_display_name(msg: &SlackMessage, ctx: &TransformContext) -> String {
    if let Some(uid) = msg.user.as_deref() {
        if let Some(name) = ctx.user_names.get(uid) {
            return name.clone();
        }
    }
    if let Some(p) = &msg.user_profile {
        for candidate in [
            p.display_name.as_deref(),
            p.real_name.as_deref(),
            p.name.as_deref(),
        ] {
            if let Some(s) = candidate.map(str::trim).filter(|s| !s.is_empty()) {
                return s.to_string();
            }
        }
    }
    if let Some(bp) = &msg.bot_profile {
        if let Some(name) = bp.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return name.to_string();
        }
    }
    if let Some(username) = msg
        .username
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return username.to_string();
    }
    msg.user.clone().unwrap_or_else(|| "Slack user".to_string())
}

fn format_body(msg: &SlackMessage, ctx: &TransformContext, has_actor_pubkey: bool) -> String {
    let mut sections: Vec<String> = Vec::new();
    let converted = convert_slack_mrkdwn(&msg.text, &ctx.user_names, &ctx.channel_names);
    let body = converted.trim();

    if !has_actor_pubkey {
        let name = resolve_display_name(msg, ctx);
        if body.is_empty() {
            sections.push(format!("**{name}**"));
        } else {
            sections.push(format!("**{name}**\n{body}"));
        }
    } else if !body.is_empty() {
        sections.push(body.to_string());
    }

    for file in &msg.files {
        let label = file
            .name
            .as_deref()
            .or(file.title.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("attachment");
        let size_note = file
            .size
            .map(|b| format!(" ({})", format_byte_size(b)))
            .unwrap_or_default();
        sections.push(format!(
            "📎 `{label}`{size_note} — attachment not included in export"
        ));
    }

    if !msg.reactions.is_empty() {
        let parts: Vec<String> = msg
            .reactions
            .iter()
            .filter(|r| r.count > 0)
            .map(|r| format!("{} {}", reaction_glyph(&r.name), r.count))
            .collect();
        if !parts.is_empty() {
            sections.push(parts.join(" · "));
        }
    }

    if sections.is_empty() {
        "(empty message)".to_string()
    } else {
        sections.join("\n\n")
    }
}

/// Transform a channel's Slack messages into deterministic, relay-signed Buzz
/// `kind:9` events preserving original timestamps, thread ancestry, and
/// verified employee attribution via `["actor", pubkey]`.
pub fn build_imported_events(
    relay_keys: &Keys,
    channel_id: Uuid,
    messages: Vec<SlackMessage>,
    ctx: &TransformContext,
    cutoff_before_ts: Option<i64>,
) -> Result<TransformedChannel, String> {
    let channel_str = channel_id.to_string();

    // Filter, deduplicate by Slack `ts`, and sort ascending chronologically.
    let mut seen_ts: HashSet<String> = HashSet::new();
    let mut parsed: Vec<(i64, u32, SlackMessage)> = Vec::new();

    for msg in messages {
        if !msg.msg_type.is_empty() && msg.msg_type != "message" {
            continue;
        }
        if let Some(sub) = msg.subtype.as_deref() {
            if SKIPPED_SUBTYPES.contains(&sub) {
                continue;
            }
        }
        let Some((secs, millis)) = parse_slack_ts(&msg.ts) else {
            continue;
        };
        if let Some(cutoff) = cutoff_before_ts {
            if secs >= cutoff {
                continue;
            }
        }
        if !seen_ts.insert(msg.ts.clone()) {
            continue;
        }
        parsed.push((secs, millis, msg));
    }

    parsed.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.ts.cmp(&b.2.ts)));

    let mut root_map: HashMap<String, (Vec<u8>, String, DateTime<Utc>)> = HashMap::new();
    let mut threads_with_replies: HashSet<String> = HashSet::new();
    let mut orphan_roots_created = 0usize;
    let mut items: Vec<ImportedEventItem> = Vec::with_capacity(parsed.len());

    for (secs, millis, msg) in parsed {
        let created_at = DateTime::from_timestamp(secs, 0)
            .ok_or_else(|| format!("invalid unix timestamp: {secs}"))?;
        let is_reply = msg
            .thread_ts
            .as_deref()
            .is_some_and(|tts| !tts.is_empty() && tts != msg.ts);

        if is_reply {
            let thread_ts = msg.thread_ts.clone().unwrap();
            // Synthesize a stub root when the parent predates the export window.
            if !root_map.contains_key(&thread_ts) {
                let (root_secs, root_millis) =
                    parse_slack_ts(&thread_ts).unwrap_or((secs.saturating_sub(1), 0));
                let root_dt = DateTime::from_timestamp(root_secs, 0)
                    .ok_or_else(|| format!("invalid thread_ts timestamp: {root_secs}"))?;
                let stub_tags = vec![
                    Tag::parse(["h", &channel_str]).map_err(|e| e.to_string())?,
                    Tag::parse(["ms", &root_millis.to_string()]).map_err(|e| e.to_string())?,
                    Tag::parse(["buzz:import-source", "slack"]).map_err(|e| e.to_string())?,
                    Tag::parse(["slack:ts", &thread_ts]).map_err(|e| e.to_string())?,
                    Tag::parse(["buzz:import-stub", "true"]).map_err(|e| e.to_string())?,
                ];
                let stub_event = EventBuilder::new(
                    Kind::Custom(buzz_core::kind::KIND_STREAM_MESSAGE as u16),
                    "_Earlier Slack thread (original parent predates the export window)_",
                )
                .tags(stub_tags)
                .custom_created_at(Timestamp::from(root_secs as u64))
                .sign_with_keys(relay_keys)
                .map_err(|e| format!("failed to sign stub root event: {e}"))?;

                let stub_id_bytes = stub_event.id.as_bytes().to_vec();
                let stub_id_hex = stub_event.id.to_hex();
                root_map.insert(thread_ts.clone(), (stub_id_bytes, stub_id_hex, root_dt));
                items.push(ImportedEventItem {
                    event: stub_event,
                    thread_meta: None,
                });
                orphan_roots_created += 1;
            }
        }

        let actor_pubkey = msg
            .user
            .as_deref()
            .and_then(|uid| ctx.user_pubkeys.get(uid))
            .cloned();
        let content = format_body(&msg, ctx, actor_pubkey.is_some());

        let mut tags = vec![
            Tag::parse(["h", &channel_str]).map_err(|e| e.to_string())?,
            Tag::parse(["ms", &millis.to_string()]).map_err(|e| e.to_string())?,
            Tag::parse(["buzz:import-source", "slack"]).map_err(|e| e.to_string())?,
            Tag::parse(["slack:ts", &msg.ts]).map_err(|e| e.to_string())?,
        ];
        if let Some(ref pubkey_hex) = actor_pubkey {
            tags.push(Tag::parse(["actor", pubkey_hex]).map_err(|e| e.to_string())?);
        }

        let thread_meta = if is_reply {
            let thread_ts = msg.thread_ts.as_deref().unwrap();
            let (root_bytes, root_hex, root_dt) = root_map
                .get(thread_ts)
                .expect("root_map populated above")
                .clone();
            tags.push(Tag::parse(["e", &root_hex, "", "root"]).map_err(|e| e.to_string())?);
            tags.push(Tag::parse(["e", &root_hex, "", "reply"]).map_err(|e| e.to_string())?);
            threads_with_replies.insert(thread_ts.to_string());
            Some(ImportedThreadMeta {
                parent_event_id: Some(root_bytes.clone()),
                parent_event_created_at: Some(root_dt),
                root_event_id: Some(root_bytes),
                root_event_created_at: Some(root_dt),
                depth: 1,
                broadcast: msg.subtype.as_deref() == Some("thread_broadcast"),
            })
        } else {
            None
        };

        let signed = EventBuilder::new(
            Kind::Custom(buzz_core::kind::KIND_STREAM_MESSAGE as u16),
            content,
        )
        .tags(tags)
        .custom_created_at(Timestamp::from(secs as u64))
        .sign_with_keys(relay_keys)
        .map_err(|e| format!("failed to sign imported event: {e}"))?;

        if !is_reply {
            root_map.insert(
                msg.ts.clone(),
                (
                    signed.id.as_bytes().to_vec(),
                    signed.id.to_hex(),
                    created_at,
                ),
            );
        }

        items.push(ImportedEventItem {
            event: signed,
            thread_meta,
        });
    }

    Ok(TransformedChannel {
        items,
        thread_count: threads_with_replies.len(),
        orphan_roots_created,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_slack_timestamps_with_milliseconds() {
        assert_eq!(parse_slack_ts("1760451300.123456"), Some((1760451300, 123)));
        assert_eq!(parse_slack_ts("1760451300.5"), Some((1760451300, 500)));
        assert_eq!(parse_slack_ts("1760451300"), Some((1760451300, 0)));
        assert_eq!(parse_slack_ts("bad"), None);
    }

    #[test]
    fn converts_mrkdwn_without_creating_p_tags() {
        let mut users = HashMap::new();
        users.insert("U1".to_string(), "Alice Example".to_string());
        let mut channels = HashMap::new();
        channels.insert("C1".to_string(), "payments".to_string());

        let out = convert_slack_mrkdwn(
            "Hi <@U1> check <#C1|pay> &amp; <https://example.org|the doc> <!here> &lt;ok&gt;",
            &users,
            &channels,
        );
        assert_eq!(
            out,
            "Hi @Alice Example check #payments & [the doc](https://example.org) @here <ok>"
        );
    }

    #[test]
    fn builds_threads_orphan_roots_actor_tags_and_cutoff() {
        let relay_keys = Keys::generate();
        let alice_pubkey = Keys::generate().public_key().to_hex();
        let channel_id = Uuid::new_v4();

        let mut ctx = TransformContext::default();
        ctx.user_names
            .insert("U1".to_string(), "Alice Example".to_string());
        ctx.user_pubkeys
            .insert("U1".to_string(), alice_pubkey.clone());
        ctx.user_names
            .insert("U2".to_string(), "Bob Guest".to_string());

        let messages = vec![
            // Orphan reply whose root predated the export window
            SlackMessage {
                msg_type: "message".into(),
                ts: "1760000100.000100".into(),
                thread_ts: Some("1759000000.000000".into()),
                user: Some("U1".into()),
                text: "following up on old thread".into(),
                ..Default::default()
            },
            // Thread root
            SlackMessage {
                msg_type: "message".into(),
                ts: "1760000200.250000".into(),
                thread_ts: Some("1760000200.250000".into()),
                user: Some("U1".into()),
                text: "Root message".into(),
                files: vec![SlackFile {
                    name: Some("plan.pdf".into()),
                    size: Some(2048),
                    ..Default::default()
                }],
                reactions: vec![SlackReaction {
                    name: "+1".into(),
                    count: 3,
                }],
                ..Default::default()
            },
            // Broadcast reply from unmatched user
            SlackMessage {
                msg_type: "message".into(),
                subtype: Some("thread_broadcast".into()),
                ts: "1760000300.000000".into(),
                thread_ts: Some("1760000200.250000".into()),
                user: Some("U2".into()),
                text: "Reply broadcast".into(),
                ..Default::default()
            },
            // Noise subtype skipped
            SlackMessage {
                msg_type: "message".into(),
                subtype: Some("channel_join".into()),
                ts: "1760000350.000000".into(),
                user: Some("U2".into()),
                text: "joined".into(),
                ..Default::default()
            },
            // Message at/after cutoff skipped
            SlackMessage {
                msg_type: "message".into(),
                ts: "1760000500.000000".into(),
                user: Some("U1".into()),
                text: "after cutoff".into(),
                ..Default::default()
            },
        ];

        let transformed =
            build_imported_events(&relay_keys, channel_id, messages, &ctx, Some(1760000400))
                .unwrap();

        // 1 orphan stub + 1 orphan reply + 1 root + 1 broadcast reply = 4 events
        assert_eq!(transformed.items.len(), 4);
        assert_eq!(transformed.orphan_roots_created, 1);
        assert_eq!(transformed.thread_count, 2);

        // No p-tags emitted anywhere (no mention spam)
        for item in &transformed.items {
            assert!(
                !item
                    .event
                    .tags
                    .iter()
                    .any(|t| t.as_slice().first().map(String::as_str) == Some("p")),
                "imported events must never emit p tags"
            );
            assert!(item.event.verify().is_ok());
        }

        // Root carries Alice's actor tag, file stub, and reaction footer
        let root_item = &transformed.items[2];
        assert!(root_item.event.content.contains("Root message"));
        assert!(root_item.event.content.contains("plan.pdf"));
        assert!(root_item.event.content.contains("👍 3"));
        assert!(root_item.event.tags.iter().any(|t| {
            t.as_slice().first().map(String::as_str) == Some("actor")
                && t.as_slice().get(1).map(String::as_str) == Some(alice_pubkey.as_str())
        }));

        // Broadcast reply from unmatched user prepends bold name and sets broadcast = true
        let reply_item = &transformed.items[3];
        assert!(reply_item.event.content.starts_with("**Bob Guest**\n"));
        let tm = reply_item.thread_meta.as_ref().unwrap();
        assert!(tm.broadcast);
        assert_eq!(
            tm.root_event_id.as_deref(),
            Some(root_item.event.id.as_bytes().as_slice())
        );
    }

    #[test]
    fn event_ids_are_deterministic_for_idempotent_retries() {
        let relay_keys = Keys::generate();
        let channel_id = Uuid::new_v4();
        let ctx = TransformContext::default();
        let msg = SlackMessage {
            msg_type: "message".into(),
            ts: "1760000200.123000".into(),
            user: Some("U1".into()),
            text: "hello".into(),
            ..Default::default()
        };

        let first =
            build_imported_events(&relay_keys, channel_id, vec![msg.clone()], &ctx, None).unwrap();
        let second = build_imported_events(&relay_keys, channel_id, vec![msg], &ctx, None).unwrap();

        assert_eq!(first.items[0].event.id, second.items[0].event.id);
    }
}
