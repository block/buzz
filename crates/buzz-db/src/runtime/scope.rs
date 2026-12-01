//! The data a store call touches.

use buzz_core::CommunityId;
use nostr::PublicKey;
use uuid::Uuid;

/// The channel id of a community's home: the rows that belong to the
/// community but to no channel.
///
/// It is the all-zero UUID. Channel creation rejects it, so no real channel
/// can take it. A [`Scope::Home`] key uses it as its channel part, so every
/// tenant row has a full community and channel key.
pub const HOME_CHANNEL_ID: Uuid = Uuid::nil();

/// The data a store call touches.
///
/// A store call names one scope, so the caller states which rows it reads or
/// writes. Each scope maps to one key, or to an explicit list of keys:
///
/// | Scope | Rows | Key |
/// |---|---|---|
/// | [`Scope::Channel`] | One channel's rows: events, thread metadata, reactions, read state, channel membership | community + channel |
/// | [`Scope::User`] | One user's index rows in a community: mentions, notices, "my channels" | community + pubkey |
/// | [`Scope::Home`] | Small community-wide rows that are listed together: roster, bans, invites, tokens, channel-less events | community + [`HOME_CHANNEL_ID`] |
/// | [`Scope::Channels`] | An explicit list of channels, such as a REQ over the viewer's readable channels | the listed channel keys |
/// | [`Scope::Fleet`] | Operator and background work across communities | none; the call reads every community |
///
/// A write transaction ([`crate::CommunityTx`]) writes one community. Its
/// scope is never [`Scope::Fleet`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Scope {
    /// One channel in a community.
    Channel(CommunityId, Uuid),
    /// One user's rows in a community.
    User(CommunityId, PublicKey),
    /// The community's home: rows with no channel.
    Home(CommunityId),
    /// An explicit list of channels in a community.
    Channels(CommunityId, Vec<Uuid>),
    /// Work across communities.
    Fleet,
}

impl Scope {
    /// The community this scope is inside, or `None` for [`Scope::Fleet`].
    pub fn community(&self) -> Option<CommunityId> {
        match self {
            Self::Channel(community, _)
            | Self::User(community, _)
            | Self::Home(community)
            | Self::Channels(community, _) => Some(*community),
            Self::Fleet => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn community_is_set_for_every_scope_except_fleet() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let channel = Uuid::new_v4();
        let pubkey = nostr::Keys::generate().public_key();
        for scope in [
            Scope::Channel(community, channel),
            Scope::User(community, pubkey),
            Scope::Home(community),
            Scope::Channels(community, vec![channel]),
        ] {
            assert_eq!(scope.community(), Some(community), "{scope:?}");
        }
        assert_eq!(Scope::Fleet.community(), None);
    }

    #[test]
    fn home_channel_id_is_the_all_zero_uuid() {
        assert_eq!(HOME_CHANNEL_ID.as_bytes(), &[0u8; 16]);
    }
}
