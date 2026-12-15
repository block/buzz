//! Membership authority rules (NIP-MA, `docs/nips/NIP-MA.md`).
//!
//! A channel can name one key, its membership authority, when it is created.
//! Only that key's member list (kind:39002) sets the channel's membership, so
//! every other path that would add or remove someone is refused here or in
//! `buzz-db`. Every rule keys on the stored `channels.membership_authority`
//! column, never on the `BUZZ_MEMBERSHIP_AUTHORITY_ENABLED` flag: the flag
//! gates only whether a new create may name an authority, and turning it off
//! never unseals an existing channel.

use std::sync::Arc;

use buzz_core::channel::ChannelType;
use buzz_core::membership_authority::{is_lower_hex_key, MEMBERSHIP_AUTHORITY_TAG};
use buzz_core::TenantContext;
use buzz_db::membership_authority::AuthorityListWrite;
use nostr::{Event, PublicKey};
use uuid::Uuid;

use super::event::deliver_persistent_event;
use super::ingest::{IngestError, IngestResult};
use crate::state::AppState;

/// What a key admitted only as a channel's named membership authority is told
/// when it tries anything else: what any non-member is told.
pub(crate) const NOT_A_RELAY_MEMBER: &str = "restricted: not a relay member";

/// The kinds a key that is no community member may publish as the named
/// authority of a channel (NIP-MA): the channel's member list. The routing of
/// each limits it to a channel the signer is the authority of.
pub(crate) fn authority_only_may_write(kind: u32) -> bool {
    matches!(kind, buzz_core::kind::KIND_NIP29_GROUP_MEMBERS)
}

/// The kinds a key that is no community member may read as the named authority
/// of a channel: the channel's metadata (it needs it to sign a list) and its
/// member list. What it reads of them is limited to its own channels by the
/// grants, since it has no channel access of its own.
pub(crate) fn authority_only_may_read(kind: u32) -> bool {
    matches!(
        kind,
        buzz_core::kind::KIND_NIP29_GROUP_METADATA | buzz_core::kind::KIND_NIP29_GROUP_MEMBERS
    )
}

/// What a key admitted only as a channel's named authority is told when a read
/// is more than a plain filter of the kinds its grant covers.
pub(crate) const AUTHORITY_READS_PLAIN_ONLY: &str = "restricted: membership authority access allows plain reads of its channel's authority kinds only";

/// The members of a plain filter as raw JSON: NIP-01's own (`ids`, `authors`,
/// `kinds`, `since`, `until`, `limit`, `#<letter>`) and the two that only shape
/// a plain read (`consistency`, `before_id`). Anything else (a feed, a thread,
/// a search, an artifact, effective-edit, a git read, and whatever mode is
/// added later) dispatches before the grants are resolved and reads past them,
/// so it is refused by default.
fn is_plain_raw_filter(raw: &serde_json::Value) -> bool {
    raw.as_object().is_some_and(|filter| {
        filter.keys().all(|key| {
            matches!(
                key.as_str(),
                "ids"
                    | "authors"
                    | "kinds"
                    | "since"
                    | "until"
                    | "limit"
                    | "consistency"
                    | "before_id"
            ) || key
                .strip_prefix('#')
                .is_some_and(|tag| tag.len() == 1 && tag.chars().all(|c| c.is_ascii_alphabetic()))
        })
    })
}

/// Whether every filter is a plain read of kinds [`authority_only_may_read`]
/// allows, and names some. The one gate of an authority-only read: the REQ and
/// COUNT paths ask it of the typed filter (a `search` and a channel-name lookup,
/// which reads any listed channel without asking the grants, are the modes a
/// typed filter can carry), the HTTP routes of the raw one
/// ([`authority_only_may_read_raw`]).
pub(crate) fn authority_only_may_read_filter(filter: &nostr::Filter) -> bool {
    filter.search.is_none()
        && !buzz_core::channel_lookup::has_marker(filter)
        && filter.kinds.as_ref().is_some_and(|kinds| {
            !kinds.is_empty()
                && kinds
                    .iter()
                    .all(|kind| authority_only_may_read(u32::from(kind.as_u16())))
        })
}

/// [`authority_only_may_read_filter`] for a filter as raw JSON, as the HTTP
/// routes see it before they route on what it names: a plain filter, of kinds
/// the grant covers.
pub(crate) fn authority_only_may_read_raw(raw: &serde_json::Value) -> bool {
    is_plain_raw_filter(raw)
        && raw
            .get("kinds")
            .and_then(|kinds| kinds.as_array())
            .is_some_and(|kinds| {
                !kinds.is_empty()
                    && kinds.iter().all(|kind| {
                        kind.as_u64()
                            .and_then(|kind| u32::try_from(kind).ok())
                            .is_some_and(authority_only_may_read)
                    })
            })
}

/// Refusal for a kind:9007 that names an authority and also names members.
pub(crate) const CREATE_WITH_MEMBERS: &str = "a channel with a membership authority starts with \
     no members; its authority publishes the member list";

/// Refusal for a kind:9002 that carries `membership_authority`.
pub(crate) const AUTHORITY_IMMUTABLE: &str = "a channel's membership authority can't be changed";

/// Refusal for an authority's list whose `membership_authority` tag names
/// another key or `none`: a handoff, which a later change implements.
const HANDOFF_NOT_SUPPORTED: &str =
    "restricted: changing a membership authority is not supported yet";

/// Refusal for a kind:9023 until the relay decides requests.
pub(crate) const DECISIONS_NOT_ACCEPTED: &str =
    "restricted: membership decisions are not accepted yet";

/// The `restricted:` rejection for kind:9000, 9001, 9021 and 9022 on a channel
/// with a membership authority.
pub(crate) fn membership_set_by_authority() -> String {
    format!(
        "restricted: {}",
        buzz_core::membership_authority::MEMBERSHIP_SET_BY_AUTHORITY
    )
}

/// Refusal for a kind:5 or kind:9005 that targets the current member list
/// (kind:39002) of a channel with a membership authority. Such a list is
/// replaced by a newer one from its authority, never removed: deleting it
/// would leave the channel with no list for clients to follow.
pub(crate) const MEMBER_LIST_UNDELETABLE: &str = "a channel's current member list can't be deleted";

/// Refuses a deletion aimed at kind:39002 `kind` in `channel` when that
/// channel names a membership authority. Any other kind, a missing channel
/// and an ordinary channel pass. Callers run it after they have decided the
/// sender may delete the target, so the refusal reveals nothing a sender
/// without authority could not already see.
pub(crate) async fn refuse_member_list_deletion(
    state: &crate::state::AppState,
    community: buzz_core::CommunityId,
    kind: u32,
    channel: Option<uuid::Uuid>,
) -> anyhow::Result<()> {
    let Some(channel) = channel.filter(|_| kind == buzz_core::kind::KIND_NIP29_GROUP_MEMBERS)
    else {
        return Ok(());
    };
    match state
        .db
        .get_channel(buzz_db::Scope::Channel(community, channel))
        .await
    {
        Ok(record) if record.membership_authority.is_some() => {
            anyhow::bail!(MEMBER_LIST_UNDELETABLE)
        }
        Ok(_) | Err(buzz_db::DbError::ChannelNotFound(_)) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// The refusal for every kind:39002 that is not an accepted authority list.
/// It is the answer a client has always got for the relay's own kind.
const RELAY_ONLY: &str = "restricted: relay-only kind";

/// The channel a client-submitted kind:39002 is the member list of, when the
/// channel is a live one in this community whose membership authority signed
/// the event. Any other kind:39002 (an ordinary channel's, another signer's,
/// a missing or deleted channel's, one without exactly one `d` tag) is refused
/// with `restricted: relay-only kind`, as before.
///
/// This only routes the event. The list itself is judged by
/// [`buzz_core::membership_authority::accept`] against the stored list,
/// under the channel's locks, in [`accept_list`].
pub(crate) async fn list_channel(
    tenant: &TenantContext,
    state: &AppState,
    event: &Event,
) -> Result<Uuid, IngestError> {
    let refuse = || IngestError::Rejected(RELAY_ONLY.into());
    let mut d_tags = event
        .tags
        .iter()
        .filter(|tag| tag.kind().to_string() == "d");
    let (Some(d_tag), None) = (d_tags.next(), d_tags.next()) else {
        return Err(refuse());
    };
    let channel_id = d_tag
        .content()
        .and_then(|value| value.parse::<Uuid>().ok())
        .ok_or_else(refuse)?;
    match super::ingest::load_channel_for_write(tenant, state, channel_id).await? {
        Some(channel) if channel.membership_authority_key() == Some(event.pubkey) => Ok(channel_id),
        _ => Err(refuse()),
    }
}

/// Accept the authority's list `event` for `channel_id`: apply it to the
/// channel's membership, store it as the current list and fan it out. The
/// caller checked the signature, the signer's authentication and the write
/// gates, and that [`list_channel`] named this channel.
pub(crate) async fn accept_list(
    tenant: &TenantContext,
    state: &Arc<AppState>,
    event: &Event,
    channel_id: Uuid,
) -> Result<IngestResult, IngestError> {
    let now = u64::try_from(chrono::Utc::now().timestamp()).unwrap_or_default();
    let write = state
        .db
        .apply_authority_list(
            buzz_db::Scope::Channel(tenant.community(), channel_id),
            event,
            now,
        )
        .await
        .map_err(|error| match error {
            buzz_db::DbError::CreatedAtFloorRejected => {
                IngestError::Rejected("invalid: event timestamp too far from server time".into())
            }
            other => {
                IngestError::Internal(format!("error: member list write failed: {}", other.kind()))
            }
        })?;
    let applied = match write {
        AuthorityListWrite::Applied(applied) => applied,
        AuthorityListWrite::Refused(rejection) => {
            return Err(IngestError::Rejected(format!("invalid: {rejection}")));
        }
        // A resend of the current list, whose OK was lost: confirmed like any
        // stored event, with nothing written and no effects.
        AuthorityListWrite::Duplicate => {
            return Ok(IngestResult {
                event_id: event.id.to_hex(),
                accepted: true,
                message: "duplicate:".into(),
            });
        }
        // The channel was deleted, or its authority is not this signer, between
        // the routing read and the write.
        AuthorityListWrite::NotAuthorityChannel => {
            return Err(IngestError::Rejected(RELAY_ONLY.into()));
        }
        AuthorityListWrite::Handoff => {
            return Err(IngestError::Rejected(HANDOFF_NOT_SUPPORTED.into()));
        }
    };

    // The commit is the acceptance, and it carries the durable effect on the
    // people the list removed: their workflows in the channel are disabled in
    // it. What follows keeps the relay's caches and its subscribers in step
    // with the new membership.
    if applied.workflows_disabled > 0 {
        state
            .workflow_engine
            .invalidate_channel_workflows(tenant.community(), channel_id);
    }
    for pubkey in applied.changes.pubkeys() {
        state.invalidate_membership(tenant, channel_id, pubkey);
    }
    // The first list ends the creator's read of the channel's kind:39000: drop
    // what its cached metadata grants say.
    state.invalidate_metadata_grants(tenant, channel_id, &applied.creator);
    // What the authority may read of the channel's lists turns on the current
    // list (a list that names it a writer, or removed it as one, takes its
    // list grant away; a renewal gives it back), and the grants ride its
    // cached access: drop it with each accepted list.
    state.invalidate_metadata_grants(tenant, channel_id, &event.pubkey.to_bytes());
    // Awaited, so the list reaches the subscribers it removed before they are
    // closed below, and each of them reads the list that removed it.
    deliver_persistent_event(
        tenant,
        state,
        &applied.stored,
        buzz_core::kind::KIND_NIP29_GROUP_MEMBERS,
        &event.pubkey.to_hex(),
    )
    .await;
    super::side_effects::announce_authority_list(
        tenant,
        state,
        channel_id,
        &event.pubkey.to_bytes(),
        &applied.channel_type,
        &applied.changes,
    )
    .await;

    Ok(IngestResult {
        event_id: event.id.to_hex(),
        accepted: true,
        message: String::new(),
    })
}

/// The authority a kind:9007 names, if the relay honors it.
///
/// With `enabled` false the tag is ignored, so the create is an ordinary one
/// (the behavior of a relay that does not know the NIP). With it on, a tag
/// present must be the channel's only one, hold a 64-character lowercase hex
/// key that is a valid public key, on a stream, forum or group, and the
/// create must name no members: the channel starts with none. The error is
/// the text after the `invalid: ` prefix the caller adds.
pub(crate) fn create_authority(
    event: &Event,
    enabled: bool,
    channel_type: ChannelType,
) -> Result<Option<Vec<u8>>, &'static str> {
    if !enabled {
        return Ok(None);
    }
    let mut tags = event
        .tags
        .iter()
        .filter(|tag| tag.kind().to_string() == MEMBERSHIP_AUTHORITY_TAG);
    let Some(tag) = tags.next() else {
        return Ok(None);
    };
    if tags.next().is_some() {
        return Err("a channel create may carry only one membership_authority tag");
    }
    let authority = tag
        .content()
        .filter(|value| is_lower_hex_key(value))
        .and_then(|value| PublicKey::from_hex(value).ok())
        // A key that is no point on the curve can never sign a list.
        .filter(|key| key.xonly().is_ok())
        .ok_or("membership_authority must be a 64-character lowercase hex public key")?;
    if !matches!(
        channel_type,
        ChannelType::Stream | ChannelType::Forum | ChannelType::Group
    ) {
        return Err("only a stream, forum or group can have a membership authority");
    }
    if event.tags.iter().any(|tag| tag.kind().to_string() == "p") {
        return Err(CREATE_WITH_MEMBERS);
    }
    Ok(Some(authority.to_bytes().to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag};

    fn create(tags: &[&[&str]]) -> Event {
        EventBuilder::new(Kind::Custom(9007), "")
            .tags(
                tags.iter()
                    .map(|tag| Tag::parse(tag.iter().copied()).expect("tag")),
            )
            .sign_with_keys(&Keys::generate())
            .expect("sign")
    }

    fn key() -> String {
        Keys::generate().public_key().to_hex()
    }

    /// Flag off: the tag is ignored whatever it holds. Flag on: it is read.
    /// Mutation: stop checking `enabled` → the first assertion goes RED.
    #[test]
    fn the_flag_gates_only_creating_an_authority_channel() {
        let authority = key();
        let event = create(&[&["membership_authority", &authority]]);
        assert_eq!(
            create_authority(&event, false, ChannelType::Stream),
            Ok(None)
        );
        let bad = create(&[&["membership_authority", "nonsense"]]);
        assert_eq!(create_authority(&bad, false, ChannelType::Stream), Ok(None));
        assert_eq!(
            create_authority(&event, true, ChannelType::Stream),
            Ok(Some(hex::decode(&authority).expect("hex")))
        );
        assert_eq!(
            create_authority(&create(&[]), true, ChannelType::Stream),
            Ok(None)
        );
    }

    /// The tag value is a lowercase hex public key, once, on the right type,
    /// with no `p` tags.
    /// Mutation: drop any one of the checks in `create_authority` → RED.
    #[test]
    fn a_malformed_authority_create_is_refused() {
        let authority = key();
        let upper = authority.to_uppercase();
        for (tags, channel_type) in [
            (vec![vec!["membership_authority"]], ChannelType::Stream),
            (vec![vec!["membership_authority", ""]], ChannelType::Stream),
            (
                vec![vec!["membership_authority", &authority[..62]]],
                ChannelType::Stream,
            ),
            (
                vec![vec!["membership_authority", &upper]],
                ChannelType::Stream,
            ),
            (
                vec![vec!["membership_authority", &"0".repeat(64)]],
                ChannelType::Stream,
            ),
            (
                vec![
                    vec!["membership_authority", &authority],
                    vec!["membership_authority", &authority],
                ],
                ChannelType::Stream,
            ),
            (
                vec![vec!["membership_authority", &authority]],
                ChannelType::Dm,
            ),
            (
                vec![vec!["membership_authority", &authority]],
                ChannelType::System,
            ),
            (
                vec![vec!["membership_authority", &authority]],
                ChannelType::Workflow,
            ),
        ] {
            let event = create(&tags.iter().map(Vec::as_slice).collect::<Vec<_>>());
            assert!(
                create_authority(&event, true, channel_type).is_err(),
                "{tags:?} on {channel_type:?}"
            );
        }
        for channel_type in [ChannelType::Stream, ChannelType::Forum, ChannelType::Group] {
            let ok = create(&[&["membership_authority", &authority]]);
            assert!(create_authority(&ok, true, channel_type).is_ok());
        }
        let with_member = create(&[&["membership_authority", &authority], &["p", &key()]]);
        assert_eq!(
            create_authority(&with_member, true, ChannelType::Stream),
            Err(CREATE_WITH_MEMBERS)
        );
    }
}
