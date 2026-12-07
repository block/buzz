//! Rules for groups: channels of type `group` (see NOSTR.md, "Groups").
//!
//! A group is a named list of people. The relay keeps these rules for it on
//! every write that could break them:
//!
//! - it is always **open** and **listed**, and never expires, so anyone in
//!   the community reads its name, description and members (a kind:9007 or
//!   kind:9002 that would make it private or unlisted, or give it a `ttl`,
//!   is refused);
//! - only its owners and admins add people: `admin_adds` is always on (a
//!   kind:9007 or kind:9002 that turns it off is refused);
//! - its members are **people**, never agents, except that a key a group
//!   owns may be a guest: a kind:9007 from an agent, or one that names an
//!   agent, a kind:9000 that adds a personal agent, or a group-owned key in
//!   any role but `guest`, and one that asks for the `bot` role, are refused.
//!   The database rechecks a group-owned key in the roster write.
//!
//! A group is a list, not a chat: it takes only the kinds that manage it
//! ([`takes_kind`]), so nobody can post into it.
//!
//! An agent is a pubkey with a recorded owner (`users.agent_owner_pubkey`),
//! which the relay writes when an agent authenticates with its NIP-OA owner
//! attestation or a NIP-FI agent token, or a pubkey a group owns
//! (`agent_group_bindings`). The check runs when someone is
//! added, so a key added before its owner is first recorded counts as a
//! person and stays in the group. The type of a channel never changes, so
//! these checks run before storage without a lock.

use std::sync::Arc;

use buzz_core::channel::{ChannelType, MemberRole};
use buzz_core::kind::KIND_AGENT_OWNERSHIP;
use buzz_core::kind::{
    KIND_DELETION, KIND_NIP29_CREATE_GROUP, KIND_NIP29_DELETE_EVENT, KIND_NIP29_DELETE_GROUP,
    KIND_NIP29_EDIT_METADATA, KIND_NIP29_JOIN_REQUEST, KIND_NIP29_LEAVE_REQUEST,
    KIND_NIP29_PUT_USER, KIND_NIP29_REMOVE_USER,
};
use buzz_core::{CommunityId, TenantContext};
use buzz_db::agent_binding::{BindingChange, BindingState};
use nostr::Event;

use crate::state::AppState;

/// Refusal for a group that would be private.
pub(crate) const GROUP_MUST_BE_OPEN: &str = "a group is always open";
/// Refusal for a group that would be unlisted.
pub(crate) const GROUP_MUST_BE_LISTED: &str = "a group is always listed";
/// Refusal for a group that would expire.
pub(crate) const GROUP_NEVER_EXPIRES: &str = "a group never expires (no ttl)";
/// Refusal for a group that would let members add people.
pub(crate) const GROUP_ADMIN_ADDS_REQUIRED: &str =
    "a group always lets only owners and admins add people (admin_adds)";
/// Refusal for an agent in a group.
pub(crate) const GROUP_PEOPLE_ONLY: &str = "a group's members must be people, not agents";
/// Refusal for a group-owned key put in a group in a role other than `guest`.
pub(crate) const GROUP_AGENT_GUEST_ONLY: &str = buzz_db::agent_binding::AGENT_GUEST_ONLY;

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
/// kind:9021 is taken so that its refusal names `admin_adds`. A group takes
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
/// is open, listed and permanent and has `admin_adds` on, whatever the event
/// leaves out (a group's default visibility is open); a tag that asks
/// otherwise ([`tag_error`]) is refused rather than ignored, and so is one
/// with content, which a group takes on none of its kinds ([`takes_kind`]).
/// Other types keep what they ask for.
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
    match tag_error(event) {
        Some(error) => Err(error),
        None => Ok(true),
    }
}

/// Why a kind:9007 or kind:9002 tag would break a group: it makes the group
/// private or unlisted, gives it a `ttl`, or turns `admin_adds` off. Values
/// are validated elsewhere; this only reads the ones that would break a
/// group. `["unlisted", "false"]` and an empty `ttl` (no expiry) are fine.
pub(crate) fn tag_error(event: &Event) -> Option<&'static str> {
    for tag in event.tags.iter() {
        match (tag.kind().to_string().as_str(), tag.content()) {
            ("visibility", Some("private")) => return Some(GROUP_MUST_BE_OPEN),
            ("unlisted", Some("true")) => return Some(GROUP_MUST_BE_LISTED),
            ("ttl", Some(ttl)) if !ttl.is_empty() => return Some(GROUP_NEVER_EXPIRES),
            ("admin_adds", Some("false")) => return Some(GROUP_ADMIN_ADDS_REQUIRED),
            _ => {}
        }
    }
    None
}

/// Why one pubkey named by a kind:9000 may not be put in a group: the event
/// asks for the `bot` role, the pubkey is a personal agent (`agent_owner` is
/// its recorded owner), or a group owns it and the role is not `guest`.
pub(crate) fn put_error(
    requested: Option<MemberRole>,
    agent_owner: Option<&[u8]>,
    bound: bool,
) -> Option<&'static str> {
    if requested == Some(MemberRole::Bot) || agent_owner.is_some() {
        return Some(GROUP_PEOPLE_ONLY);
    }
    (bound && requested != Some(MemberRole::Guest)).then_some(GROUP_AGENT_GUEST_ONLY)
}

/// Refuses a group create whose creator or initial members include an agent:
/// a key with a recorded owner or a group binding.
pub(crate) async fn require_people(
    state: &Arc<AppState>,
    community: CommunityId,
    pubkeys: &[Vec<u8>],
) -> anyhow::Result<()> {
    let home = || buzz_db::Scope::Home(community);
    let users = state.db.get_agent_channel_policies(home(), pubkeys).await?;
    if users.values().any(|(_, owner)| owner.is_some())
        || !state
            .db
            .bound_agent_pubkeys(home(), pubkeys)
            .await?
            .is_empty()
    {
        anyhow::bail!(GROUP_PEOPLE_ONLY);
    }
    Ok(())
}

/// After a group archive, restore or delete commits: fan out each changed
/// binding's kind:39010, and close a suspended agent's live sessions. The
/// changes are committed, so a failure is logged.
pub(crate) async fn publish_binding_changes(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    changes: &[BindingChange],
) {
    let relay_hex = state.relay_keypair.public_key().to_hex();
    for change in changes {
        crate::handlers::event::dispatch_persistent_event(
            tenant,
            state,
            &change.receipt,
            KIND_AGENT_OWNERSHIP,
            &relay_hex,
            None,
        )
        .await;
        if change.binding.state != BindingState::Suspended {
            continue;
        }
        if let Err(error) = state
            .revoke_live_access(
                tenant,
                &change.binding.agent_pubkey,
                &change.receipt.event.id.to_hex(),
                "blocked: the agent's group is unavailable",
            )
            .await
        {
            tracing::warn!(error, "suspended agent's live access revocation failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn event(tags: &[&[&str]]) -> Event {
        let tags = tags
            .iter()
            .map(|tag| Tag::parse(tag.iter().copied()).expect("tag"));
        EventBuilder::new(Kind::Custom(9002), "")
            .tags(tags)
            .sign_with_keys(&Keys::generate())
            .expect("sign")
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

    /// Mutation: return `Ok(admin_adds)` for groups, or drop the
    /// `tag_error` refusal → RED.
    #[test]
    fn a_group_create_is_open_with_admin_adds_on() {
        let none = event(&[]);
        let off = event(&[&["admin_adds", "false"]]);
        let on = event(&[&["admin_adds", "true"]]);
        let private = event(&[&["visibility", "private"]]);
        let unlisted = event(&[&["unlisted", "true"]]);
        assert_eq!(
            create_admin_adds(ChannelType::Group, &none, false),
            Ok(true)
        );
        assert_eq!(create_admin_adds(ChannelType::Group, &on, true), Ok(true));
        assert_eq!(
            create_admin_adds(ChannelType::Group, &off, false),
            Err(GROUP_ADMIN_ADDS_REQUIRED)
        );
        assert_eq!(
            create_admin_adds(ChannelType::Group, &private, false),
            Err(GROUP_MUST_BE_OPEN)
        );
        assert_eq!(
            create_admin_adds(ChannelType::Group, &unlisted, false),
            Err(GROUP_MUST_BE_LISTED)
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

    #[test]
    fn a_group_may_not_be_closed_hidden_expired_or_opened_to_member_adds() {
        for (tags, expected) in [
            (
                &[&["visibility", "private"][..]][..],
                Some(GROUP_MUST_BE_OPEN),
            ),
            (
                &[&["admin_adds", "false"][..]][..],
                Some(GROUP_ADMIN_ADDS_REQUIRED),
            ),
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
    fn only_people_and_group_owned_guests_may_be_put_in_a_group() {
        let owner = [7u8; 32];
        for (requested, agent_owner, bound, expected) in [
            (None, None, false, None),
            (Some(MemberRole::Admin), None, false, None),
            (Some(MemberRole::Bot), None, false, Some(GROUP_PEOPLE_ONLY)),
            (None, Some(&owner[..]), false, Some(GROUP_PEOPLE_ONLY)),
            (
                Some(MemberRole::Guest),
                Some(&owner[..]),
                false,
                Some(GROUP_PEOPLE_ONLY),
            ),
            (Some(MemberRole::Guest), None, true, None),
            (None, None, true, Some(GROUP_AGENT_GUEST_ONLY)),
            (
                Some(MemberRole::Owner),
                None,
                true,
                Some(GROUP_AGENT_GUEST_ONLY),
            ),
            (Some(MemberRole::Bot), None, true, Some(GROUP_PEOPLE_ONLY)),
        ] {
            assert_eq!(
                put_error(requested, agent_owner, bound),
                expected,
                "{requested:?} {agent_owner:?} {bound}"
            );
        }
    }
}
