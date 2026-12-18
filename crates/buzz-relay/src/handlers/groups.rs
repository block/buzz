//! Rules for groups: channels of type `group` (see NOSTR.md, "Groups").
//!
//! A group is a named list of people. The relay keeps these rules for it on
//! every write that could break them:
//!
//! - it is always **open** and **listed**, and never expires, so anyone in
//!   the community reads its name, description and members (a kind:9007 or
//!   kind:9002 that would make it private or unlisted, or give it a `ttl`,
//!   is refused);
//! - its members are **people**, never agents: a kind:9007 from an agent, or
//!   one that names an agent, a kind:9000 that adds an agent or asks for the
//!   `bot` role, and a kind:9021 from an agent, are refused.
//!
//! Who may add people is a channel setting, as in any open channel.
//! `admin_adds` is on unless a kind:9007 or kind:9002 turns it off. While it
//! is on, only owners and admins add people and nobody joins on their own.
//! Once it is off, a kind:9021 and a member's kind:9000 follow the channel
//! rules: `join_role`, `channel_add_policy` and the rest.
//!
//! A group is a list, not a chat: it takes only the kinds that manage it
//! ([`takes_kind`]), so nobody can post into it.
//!
//! An agent is a pubkey with a recorded owner (`users.agent_owner_pubkey`),
//! which the relay writes when an agent authenticates with its NIP-OA owner
//! attestation or a NIP-FI agent token. The check runs when someone is
//! added, so a key added before its owner is first recorded counts as a
//! person and stays in the group. The type of a channel never changes, so
//! these checks run before storage without a lock.

use std::sync::Arc;

use buzz_core::channel::{ChannelType, MemberRole};
use buzz_core::kind::{
    KIND_DELETION, KIND_FORUM_COMMENT, KIND_FORUM_POST, KIND_NIP29_CREATE_GROUP,
    KIND_NIP29_DELETE_EVENT, KIND_NIP29_DELETE_GROUP, KIND_NIP29_EDIT_METADATA,
    KIND_NIP29_JOIN_REQUEST, KIND_NIP29_LEAVE_REQUEST, KIND_NIP29_PUT_USER, KIND_NIP29_REMOVE_USER,
    KIND_STREAM_MESSAGE, KIND_STREAM_MESSAGE_EDIT, KIND_STREAM_MESSAGE_V2,
};
use buzz_core::CommunityId;
use nostr::Event;

use crate::state::AppState;

/// Refusal for a group that would be private.
pub(crate) const GROUP_MUST_BE_OPEN: &str = "a group is always open";
/// Refusal for a group that would be unlisted.
pub(crate) const GROUP_MUST_BE_LISTED: &str = "a group is always listed";
/// Refusal for a group that would expire.
pub(crate) const GROUP_NEVER_EXPIRES: &str = "a group never expires (no ttl)";
/// Refusal for an agent in a group.
pub(crate) const GROUP_PEOPLE_ONLY: &str = "a group's members must be people, not agents";
/// Refusal for the write-only `writer` role in a group, which takes no posts.
pub(crate) const GROUP_NO_WRITERS: &str = "a group has no writer role";

/// Refusal for a group create on a relay run with `BUZZ_GROUPS_ENABLED=false`.
/// Only creation is off: every group rule still holds for existing groups.
pub(crate) const GROUP_CREATION_OFF: &str = "group creation is turned off on this relay";

/// Whether `channel_type` (a stored channel type) is a group.
pub(crate) fn is_group(channel_type: &str) -> bool {
    channel_type == ChannelType::Group.as_str()
}

/// Refusal for a post, reaction, huddle or any other kind a group does not
/// take.
pub(crate) const GROUP_TAKES_NO_POSTS: &str = "a group is a list of people and takes no posts";

/// Whether a group takes events of `kind`: only the kinds that create,
/// edit, delete or change the members of a group, plus deletions (kind:5
/// and kind:9005), so an admin can still remove anything that got in. A
/// kind:9021 is taken: with `admin_adds` off a person joins by it, and with
/// it on its refusal names `admin_adds`. A group takes
/// none of them with content (see [`create_admin_adds`] for a create): each
/// would be another post.
pub(crate) fn takes_kind(kind: u32) -> bool {
    matches!(
        kind,
        KIND_DELETION
            | KIND_NIP29_PUT_USER
            | KIND_NIP29_REMOVE_USER
            | KIND_NIP29_EDIT_METADATA
            | KIND_NIP29_DELETE_EVENT
            | KIND_NIP29_CREATE_GROUP
            | KIND_NIP29_DELETE_GROUP
            | KIND_NIP29_JOIN_REQUEST
            | KIND_NIP29_LEAVE_REQUEST
    )
}

/// The `admin_adds` a new channel gets, or why its kind:9007 is refused.
/// `admin_adds` is the value its tags ask for, `false` when absent. A group
/// is open, listed and permanent, whatever the event leaves out (a group's
/// default visibility is open); a tag that asks otherwise ([`tag_error`]) is
/// refused rather than ignored, and so is one with content, which a group
/// takes on none of its kinds ([`takes_kind`]). A group keeps `admin_adds`
/// on unless the event turns it off: absent means on. Other types keep what
/// they ask for.
pub(crate) fn create_admin_adds(
    channel_type: ChannelType,
    event: &Event,
    admin_adds: bool,
) -> Result<bool, &'static str> {
    if channel_type != ChannelType::Group {
        return Ok(admin_adds);
    }
    if !event.content.is_empty() {
        return Err(GROUP_TAKES_NO_POSTS);
    }
    if let Some(error) = tag_error(event) {
        return Err(error);
    }
    let asked = event
        .tags
        .iter()
        .any(|tag| tag.kind().to_string() == "admin_adds");
    Ok(!asked || admin_adds)
}

/// Why a kind:9007 or kind:9002 tag would break a group: it makes the group
/// private or unlisted, or gives it a `ttl`. Values
/// are validated elsewhere; this only reads the ones that would break a
/// group. `["unlisted", "false"]` and an empty `ttl` (no expiry) are fine.
pub(crate) fn tag_error(event: &Event) -> Option<&'static str> {
    for tag in event.tags.iter() {
        match (tag.kind().to_string().as_str(), tag.content()) {
            ("visibility", Some("private")) => return Some(GROUP_MUST_BE_OPEN),
            ("unlisted", Some("true")) => return Some(GROUP_MUST_BE_LISTED),
            ("ttl", Some(ttl)) if !ttl.is_empty() => return Some(GROUP_NEVER_EXPIRES),
            _ => {}
        }
    }
    None
}

/// Refusal for `mentionable` on a relay run without
/// `BUZZ_MENTIONABLE_GROUPS=true`.
pub(crate) const MENTIONABLE_GROUPS_OFF: &str = "mentionable groups are turned off on this relay";

/// A group's mention settings as a kind:9007 or kind:9002 asks for them:
/// the parsed `handle` tag and the `mentionable` flag, each `None` when
/// absent.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct MentionSettings {
    pub handle: Option<String>,
    pub mentionable: Option<bool>,
}

/// Reads and checks the `handle` and `mentionable` tags of a kind:9007 or
/// kind:9002 for a channel of `channel_type`: only a group takes them, a
/// handle must parse ([`buzz_core::channel::parse_group_handle`]), and
/// `mentionable` may be turned on only while `mentionable_groups` (the
/// relay's switch) is on. Turning it off is always allowed. Who may set
/// them (owners and admins) is decided with the other privileged tags.
pub(crate) fn mention_settings(
    channel_type: &str,
    event: &Event,
    mentionable_groups: bool,
) -> Result<MentionSettings, String> {
    let mut settings = MentionSettings::default();
    for tag in event.tags.iter() {
        match tag.kind().to_string().as_str() {
            "handle" => {
                let raw = tag.content().ok_or("handle tag must have a value")?;
                settings.handle = Some(buzz_core::channel::parse_group_handle(raw)?);
            }
            "mentionable" => {
                settings.mentionable = Some(match tag.content() {
                    Some("true") => true,
                    Some("false") => false,
                    Some(v) => {
                        return Err(format!(
                            "invalid mentionable value: {v} (must be \"true\" or \"false\")"
                        ))
                    }
                    None => return Err("mentionable tag must have a value".into()),
                });
            }
            _ => {}
        }
    }
    if settings == MentionSettings::default() {
        return Ok(settings);
    }
    if !is_group(channel_type) {
        return Err(buzz_db::channel::GROUP_SETTINGS_ONLY.into());
    }
    if settings.mentionable == Some(true) && !mentionable_groups {
        return Err(MENTIONABLE_GROUPS_OFF.into());
    }
    Ok(settings)
}

/// Most distinct groups one event may mention with `g` tags: the composer's
/// recipient limit, which also bounds the lookup.
pub(crate) const MAX_GROUP_MENTIONS: usize = 32;

/// Refusal for a `g` tag that names no mentionable group of the community.
/// One reason for every such case, so a refusal does not tell a missing
/// group from a private channel or another community's group.
pub(crate) const GROUP_MENTION_INVALID: &str =
    "g tag must name a mentionable group in this community";

/// Whether events of `kind` mention groups with `g` tags: the kinds that
/// mention people with `p` tags (messages, their edits, forum posts and
/// comments). Every other kind keeps `g` for its own uses, such as a NIP-52
/// geohash or a NIP-PMA generation.
pub(crate) fn mentions_groups(kind: u32) -> bool {
    MENTIONS_GROUPS_KINDS.contains(&kind)
}

/// The kinds [`mentions_groups`] names, for a NIP-11 descriptor.
pub(crate) const MENTIONS_GROUPS_KINDS: [u32; 5] = [
    KIND_STREAM_MESSAGE,
    KIND_STREAM_MESSAGE_V2,
    KIND_STREAM_MESSAGE_EDIT,
    KIND_FORUM_POST,
    KIND_FORUM_COMMENT,
];

/// The distinct group ids `event`'s `g` tags name, or why they are refused:
/// a `g` tag whose value is not a UUID in its canonical lowercase,
/// hyphenated form (the form `#g` filters match exactly), or more than
/// [`MAX_GROUP_MENTIONS`] distinct groups.
pub(crate) fn mentioned_group_ids(event: &Event) -> Result<Vec<uuid::Uuid>, String> {
    let mut ids = std::collections::BTreeSet::new();
    for tag in event.tags.iter() {
        if !is_group_tag(tag) {
            continue;
        }
        let id = tag
            .content()
            .and_then(canonical_group_id)
            .ok_or(GROUP_MENTION_INVALID)?;
        ids.insert(id);
        if ids.len() > MAX_GROUP_MENTIONS {
            return Err(format!(
                "at most {MAX_GROUP_MENTIONS} groups may be mentioned in one event"
            ));
        }
    }
    Ok(ids.into_iter().collect())
}

/// Whether `tag` is a group mention's tag: its name is `g`. Ingest and
/// push both read `g` tags through this and [`canonical_group_id`], so they
/// agree on which tags count.
fn is_group_tag(tag: &nostr::Tag) -> bool {
    tag.as_slice().first().map(String::as_str) == Some("g")
}

/// The group a `g` value names: a UUID in canonical lowercase hyphenated
/// form, and nothing for any other spelling.
fn canonical_group_id(value: &str) -> Option<uuid::Uuid> {
    uuid::Uuid::parse_str(value)
        .ok()
        .filter(|id| id.to_string() == value)
}

/// The groups a channel event mentions, as push reads them: the first
/// [`MAX_GROUP_MENTIONS`] distinct canonical ids among its `g` tags, and
/// none unless it has a channel and a kind that [`mentions_groups`]. Unlike
/// [`mentioned_group_ids`] it skips what ingest would refuse instead of
/// failing, since an event stored by an older relay or with mentions off
/// was never checked.
pub(crate) fn mentioned_groups_lenient(event: &buzz_core::StoredEvent) -> Vec<uuid::Uuid> {
    if event.channel_id.is_none() || !mentions_groups(u32::from(event.event.kind.as_u16())) {
        return Vec::new();
    }
    let mut ids = Vec::new();
    for tag in event.event.tags.iter() {
        if !is_group_tag(tag) {
            continue;
        }
        let Some(id) = tag.content().and_then(canonical_group_id) else {
            continue;
        };
        if !ids.contains(&id) {
            ids.push(id);
            if ids.len() == MAX_GROUP_MENTIONS {
                break;
            }
        }
    }
    ids
}

/// Checks the `g` tags of a channel event of a kind that
/// [`mentions_groups`]: each must name a mentionable group of `community`
/// (unarchived, undeleted, `mentionable` on). Like a `p` mention, it does not
/// depend on a channel-scoped token's channels. While the relay's
/// `mentionable_groups` switch is off, `g` tags are left alone: they reach
/// nobody while it stays off, since push and reads ignore them too. Without
/// `g` tags, and with the switch off, it reads nothing.
pub(crate) async fn check_group_mentions(
    state: &AppState,
    community: CommunityId,
    event: &Event,
) -> Result<(), crate::handlers::ingest::IngestError> {
    use crate::handlers::ingest::IngestError;
    if !state.config.mentionable_groups || !mentions_groups(u32::from(event.kind.as_u16())) {
        return Ok(());
    }
    let ids =
        mentioned_group_ids(event).map_err(|e| IngestError::Rejected(format!("invalid: {e}")))?;
    if ids.is_empty() {
        return Ok(());
    }
    let refused = || IngestError::Rejected(format!("invalid: {GROUP_MENTION_INVALID}"));
    // The writer pool, like the other ingest checks: a replica could still
    // call a group mentionable after its owner turned that off.
    let found = state
        .db
        .mentionable_groups_among(buzz_db::Scope::Channels(community, ids.clone()))
        .await
        .map_err(|e| IngestError::Internal(format!("error: {}", e.kind())))?;
    if ids.iter().all(|id| found.contains(id)) {
        Ok(())
    } else {
        Err(refused())
    }
}

/// Why one person named by a kind:9000 may not be put in a group: they are
/// an agent (`agent_owner` is their recorded owner), or the event asks
/// for the `bot` role, or for `writer`, which means nothing in a group.
pub(crate) fn put_error(
    requested: Option<MemberRole>,
    agent_owner: Option<&[u8]>,
) -> Option<&'static str> {
    if requested == Some(MemberRole::Writer) {
        return Some(GROUP_NO_WRITERS);
    }
    (requested == Some(MemberRole::Bot) || agent_owner.is_some()).then_some(GROUP_PEOPLE_ONLY)
}

/// Refuses a kind:9021 from `pubkey` into a group when they are an agent,
/// with [`put_error`]'s people-only check. A join asks for no role, and the
/// `member` or `guest` a channel's `join_role` gives is one `put_error` takes.
pub(crate) async fn require_person_joining(
    state: &Arc<AppState>,
    community: CommunityId,
    pubkey: &[u8],
) -> anyhow::Result<Option<&'static str>> {
    let policies = state
        .db
        .get_agent_channel_policies(buzz_db::Scope::Home(community), &[pubkey.to_vec()])
        .await?;
    let owner = policies.get(pubkey).and_then(|(_, owner)| owner.as_deref());
    Ok(put_error(None, owner))
}

/// Which of `groups` `pubkey` is a member of: the one group-membership check
/// behind every `#g` read, live admission and live delivery alike.
///
/// A group in the reader's cached member set (any role but `writer`, which a
/// group never gives) is a member. A group the cache lacks is confirmed
/// against the database (active membership and group type, one batch for all
/// of them) before it is reported as not a member, since the cache may
/// predate the reader joining it on another pod: the same rule as
/// `req::confirm_requested_channel_access` for channels. A group confirmed
/// that way drops the stale cached set on this pod, so later checks agree.
pub(crate) async fn reader_groups_among(
    state: &AppState,
    community: CommunityId,
    pubkey: &[u8],
    groups: &[uuid::Uuid],
) -> Result<std::collections::HashSet<uuid::Uuid>, buzz_db::DbError> {
    let cached = state.member_groups_cached(community, pubkey).await?;
    let mut found: std::collections::HashSet<uuid::Uuid> = groups
        .iter()
        .filter(|group| cached.contains(group))
        .copied()
        .collect();
    let mut missing: Vec<uuid::Uuid> = groups
        .iter()
        .filter(|group| !cached.contains(group))
        .copied()
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if missing.is_empty() {
        return Ok(found);
    }
    let members: std::collections::HashSet<uuid::Uuid> = state
        .db
        .membership_pairs(
            buzz_db::Scope::Channels(community, missing.clone()),
            &[pubkey.to_vec()],
        )
        .await?
        .into_iter()
        .map(|(channel_id, _)| channel_id)
        .collect();
    if members.is_empty() {
        return Ok(found);
    }
    let group_type = ChannelType::Group.as_str();
    let confirmed: Vec<uuid::Uuid> = state
        .db
        .named_only_channels_among(buzz_db::Scope::Channels(
            community,
            members.into_iter().collect(),
        ))
        .await?
        .into_iter()
        .filter(|(_, channel_type)| channel_type == group_type)
        .map(|(id, _)| id)
        .collect();
    if let Some(&first) = confirmed.first() {
        state.invalidate_membership_local(community, first, pubkey);
    }
    found.extend(confirmed);
    Ok(found)
}

/// Refuses a group create whose creator or initial members include an agent.
pub(crate) async fn require_people(
    state: &Arc<AppState>,
    community: CommunityId,
    pubkeys: &[Vec<u8>],
) -> anyhow::Result<()> {
    let users = state
        .db
        .get_agent_channel_policies(buzz_db::Scope::Home(community), pubkeys)
        .await?;
    if users.values().any(|(_, owner)| owner.is_some()) {
        anyhow::bail!(GROUP_PEOPLE_ONLY);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    /// The kinds whose `g` tags mention groups: the five that `p`-mention
    /// people, and no other.
    /// Mutation: drop any arm of `mentions_groups` → RED.
    #[test]
    fn mentions_groups_covers_the_p_mention_kinds() {
        for kind in [9, 40002, 40003, 45001, 45003] {
            assert!(mentions_groups(kind), "{kind}");
        }
        for kind in [1, 5, 7, 9000, 9002, 9007, 30023, 45002, 46010] {
            assert!(!mentions_groups(kind), "{kind}");
        }
    }

    fn event(tags: &[&[&str]]) -> Event {
        let tags = tags
            .iter()
            .map(|tag| Tag::parse(tag.iter().copied()).expect("tag"));
        EventBuilder::new(Kind::Custom(9002), "")
            .tags(tags)
            .sign_with_keys(&Keys::generate())
            .expect("sign")
    }

    /// Only a group takes `handle` and `mentionable`; a handle must parse,
    /// and `mentionable` turns on only while the switch is on (off always
    /// works).
    /// Mutation: drop the group check, the handle parse or the switch check
    /// from `mention_settings` → RED.
    #[test]
    fn mention_settings_take_only_valid_group_values() {
        let group = ChannelType::Group.as_str();
        let stream = ChannelType::Stream.as_str();
        let none = event(&[&["name", "x"]]);
        assert_eq!(
            mention_settings(stream, &none, false),
            Ok(MentionSettings::default())
        );
        let on = event(&[&["mentionable", "true"], &["handle", "@Design"]]);
        assert_eq!(
            mention_settings(group, &on, true),
            Ok(MentionSettings {
                handle: Some("design".into()),
                mentionable: Some(true),
            })
        );
        assert_eq!(
            mention_settings(group, &on, false),
            Err(MENTIONABLE_GROUPS_OFF.to_string())
        );
        let off = event(&[&["mentionable", "false"]]);
        assert_eq!(
            mention_settings(group, &off, false).map(|s| s.mentionable),
            Ok(Some(false))
        );
        let handle_only = event(&[&["handle", "ops"]]);
        assert!(mention_settings(group, &handle_only, false).is_ok());
        for stray in [&on, &off, &handle_only] {
            assert_eq!(
                mention_settings(stream, stray, true),
                Err(buzz_db::channel::GROUP_SETTINGS_ONLY.to_string())
            );
        }
        for bad in [
            event(&[&["handle", "design team"]]),
            event(&[&["handle"]]),
            event(&[&["mentionable", "yes"]]),
            event(&[&["mentionable"]]),
        ] {
            assert!(mention_settings(group, &bad, true).is_err());
        }
    }

    /// `g` tags parse to distinct UUIDs, up to the cap; an empty or non-UUID
    /// value is refused.
    /// Mutation: drop the UUID check, the dedupe or the cap → RED.
    #[test]
    fn mentioned_group_ids_are_distinct_uuids_up_to_the_cap() {
        // Fixed ids with letters: an all-digit UUID has no uppercase form.
        let a = "0f8e2c4a-6b1d-4e3f-9a7c-5d2b8e1f0a3c".to_owned();
        let b = "b3c9d1e7-2f4a-4c8b-a6d0-e5f7a9b1c3d2".to_owned();
        let ids = mentioned_group_ids(&event(&[&["g", &a], &["p", "x"], &["g", &b], &["g", &a]]))
            .expect("two groups");
        assert_eq!(ids.len(), 2);
        assert!(mentioned_group_ids(&event(&[&["p", "x"]]))
            .unwrap()
            .is_empty());
        let upper = a.to_uppercase();
        let simple = uuid::Uuid::parse_str(&a).unwrap().simple().to_string();
        for bad in [
            event(&[&["g"]]),
            event(&[&["g", "design"]]),
            event(&[&["g", ""]]),
            event(&[&["g", &upper]]),
            event(&[&["g", &simple]]),
        ] {
            assert_eq!(
                mentioned_group_ids(&bad),
                Err(GROUP_MENTION_INVALID.to_string())
            );
        }
        let many: Vec<String> = (0..=MAX_GROUP_MENTIONS)
            .map(|_| uuid::Uuid::new_v4().to_string())
            .collect();
        let tags: Vec<[&str; 2]> = many.iter().map(|id| ["g", id.as_str()]).collect();
        let tags: Vec<&[&str]> = tags.iter().map(|t| &t[..]).collect();
        assert!(mentioned_group_ids(&event(&tags)).is_err());
        let tags: Vec<&[&str]> = tags[..MAX_GROUP_MENTIONS].to_vec();
        assert_eq!(
            mentioned_group_ids(&event(&tags)).unwrap().len(),
            MAX_GROUP_MENTIONS
        );
    }

    /// A group create carries no content: it would be the group's first
    /// post. A stream's create keeps its content.
    /// Mutation: drop the content refusal from `create_admin_adds` → RED.
    #[test]
    fn a_group_create_carries_no_content() {
        let create = EventBuilder::new(Kind::Custom(9007), "hello")
            .sign_with_keys(&Keys::generate())
            .expect("sign");
        assert_eq!(
            create_admin_adds(ChannelType::Group, &create, false),
            Err(GROUP_TAKES_NO_POSTS)
        );
        assert_eq!(
            create_admin_adds(ChannelType::Stream, &create, false),
            Ok(false)
        );
    }

    /// A group create keeps `admin_adds` on unless it turns it off, and
    /// stays open, listed and permanent. Other types keep what they ask for.
    /// Mutation: return `Ok(true)` for every group create → RED; return
    /// `Ok(admin_adds)` when the tag is absent → RED; or drop the
    /// `tag_error` refusal → RED.
    #[test]
    fn a_group_create_is_open_and_keeps_admin_adds_unless_turned_off() {
        let none = event(&[]);
        let off = event(&[&["admin_adds", "false"]]);
        let on = event(&[&["admin_adds", "true"]]);
        let private = event(&[&["visibility", "private"]]);
        let unlisted = event(&[&["unlisted", "true"]]);
        let ttl = event(&[&["ttl", "3600"]]);
        // Absent means on: the caller's parse of a missing tag is `false`.
        assert_eq!(
            create_admin_adds(ChannelType::Group, &none, false),
            Ok(true)
        );
        assert_eq!(create_admin_adds(ChannelType::Group, &on, true), Ok(true));
        assert_eq!(
            create_admin_adds(ChannelType::Group, &off, false),
            Ok(false)
        );
        for (refused, reason) in [
            (&private, GROUP_MUST_BE_OPEN),
            (&unlisted, GROUP_MUST_BE_LISTED),
            (&ttl, GROUP_NEVER_EXPIRES),
        ] {
            assert_eq!(
                create_admin_adds(ChannelType::Group, refused, false),
                Err(reason)
            );
        }
        // A refused tag stays refused beside `admin_adds` off.
        let off_private = event(&[&["admin_adds", "false"], &["visibility", "private"]]);
        assert_eq!(
            create_admin_adds(ChannelType::Group, &off_private, false),
            Err(GROUP_MUST_BE_OPEN)
        );
        // Other types keep what they ask for.
        assert_eq!(
            create_admin_adds(ChannelType::Stream, &none, false),
            Ok(false)
        );
        assert_eq!(
            create_admin_adds(ChannelType::Stream, &off, false),
            Ok(false)
        );
        assert_eq!(create_admin_adds(ChannelType::System, &on, true), Ok(true));
    }

    /// Mutation: drop the `ttl`, `unlisted` or `visibility` arm of
    /// `tag_error`, or refuse `admin_adds` again → RED.
    #[test]
    fn a_group_may_not_be_closed_hidden_or_expired() {
        for (tags, expected) in [
            (
                &[&["visibility", "private"][..]][..],
                Some(GROUP_MUST_BE_OPEN),
            ),
            (&[&["admin_adds", "false"][..]][..], None),
            (&[&["admin_adds", "true"][..]][..], None),
            (&[&["unlisted", "true"][..]][..], Some(GROUP_MUST_BE_LISTED)),
            (&[&["ttl", "3600"][..]][..], Some(GROUP_NEVER_EXPIRES)),
            (
                &[
                    &["visibility", "open"][..],
                    &["admin_adds", "true"][..],
                    &["unlisted", "false"][..],
                    &["ttl", ""][..],
                ][..],
                None,
            ),
            (
                &[&["name", "design"][..], &["about", "people"][..]][..],
                None,
            ),
        ] {
            assert_eq!(tag_error(&event(tags)), expected, "{tags:?}");
        }
    }

    #[test]
    fn only_people_may_be_put_in_a_group() {
        let owner = [7u8; 32];
        assert_eq!(put_error(None, None), None);
        assert_eq!(put_error(Some(MemberRole::Admin), None), None);
        assert_eq!(put_error(None, Some(&owner)), Some(GROUP_PEOPLE_ONLY));
        assert_eq!(
            put_error(Some(MemberRole::Bot), None),
            Some(GROUP_PEOPLE_ONLY)
        );
        assert_eq!(
            put_error(Some(MemberRole::Writer), None),
            Some(GROUP_NO_WRITERS)
        );
    }
}
