//! Membership authority rules (NIP-MA, `docs/nips/NIP-MA.md`).
//!
//! A channel can name one key, its membership authority, when it is created.
//! Only that key's member list (kind:39002) sets the channel's membership, so
//! every other path that would add or remove someone is refused here or in
//! `buzz-db`. Every rule keys on the stored `channels.membership_authority`
//! column, never on the `BUZZ_MEMBERSHIP_AUTHORITY_ENABLED` flag: the flag
//! gates only whether a new create may name an authority, and turning it off
//! never unseals an existing channel.

use buzz_core::channel::ChannelType;
use buzz_core::membership_authority::{is_lower_hex_key, MEMBERSHIP_AUTHORITY_TAG};
use buzz_core::TenantContext;
use nostr::{Event, PublicKey};

use super::ingest::IngestError;
use crate::state::AppState;

/// Refusal for a kind:9007 that names an authority and also names members.
pub(crate) const CREATE_WITH_MEMBERS: &str = "a channel with a membership authority starts with \
     no members; its authority publishes the member list";

/// Refusal for a kind:9002 that carries `membership_authority`.
pub(crate) const AUTHORITY_IMMUTABLE: &str = "a channel's membership authority can't be changed";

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

/// The refusal of a channel that would name a membership authority while the
/// community still has kind:39000 metadata without its `community` tag. A
/// replica of an older release can keep writing such rows until it drains, so
/// the relay checks at the moment of creation rather than trusting a repair
/// that reported clean earlier.
pub(crate) const METADATA_NOT_REPAIRED: &str = buzz_db::group_discovery::METADATA_NOT_REPAIRED;

/// Refuse to create a channel with a membership authority (the caller has
/// parsed one) while any live channel of the community has a kind:39000
/// without the `community` tag. One indexed existence read, made only for a
/// create that names an authority, never for an ordinary request.
pub(crate) async fn require_repaired_metadata(
    tenant: &TenantContext,
    state: &AppState,
) -> Result<(), IngestError> {
    let untagged = state
        .db
        .community_has_untagged_group_metadata(
            buzz_db::Scope::Community(tenant.community()),
            state.relay_keypair.public_key().as_bytes(),
        )
        .await
        .map_err(|error| {
            IngestError::Internal(format!("error: metadata check failed: {}", error.kind()))
        })?;
    if untagged {
        return Err(IngestError::Rejected(format!(
            "error: {METADATA_NOT_REPAIRED}"
        )));
    }
    Ok(())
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
