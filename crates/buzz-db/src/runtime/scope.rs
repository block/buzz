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
/// writes. Each scope maps to one key, to an explicit list of keys, or to the
/// whole community:
///
/// | Scope | Rows | Key |
/// |---|---|---|
/// | [`Scope::Channel`] | One channel's rows: events, thread metadata, reactions, read state, channel membership | community + channel |
/// | [`Scope::User`] | One user's index rows in a community: mentions, notices, "my channels" | community + pubkey |
/// | [`Scope::Home`] | Small community-wide rows that are listed together: roster, bans, invites, tokens, channel-less events | community + [`HOME_CHANNEL_ID`] |
/// | [`Scope::Channels`] | An explicit list of channels, such as a REQ over the viewer's readable channels | the listed channel keys |
/// | [`Scope::Community`] | Rows in any channel of the community, found without a channel key: an unpinned query, a bulk scan, a cross-channel cleanup | every key in the community |
/// | [`Scope::Fleet`] | Operator and background work across communities | none; the call reads every community |
///
/// [`Scope::Home`] and [`Scope::Community`] are different. A home call
/// touches one key. A community call touches every key in the community, so
/// it is the list of calls that still need work before the data can be split
/// by channel.
///
/// A write transaction ([`crate::CommunityTx`]) takes a [`WriteScope`], which
/// has no variant for [`Scope::Channels`] or [`Scope::Fleet`].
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
    /// Rows in any channel of a community, found without a channel key.
    Community(CommunityId),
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
            | Self::Channels(community, _)
            | Self::Community(community) => Some(*community),
            Self::Fleet => None,
        }
    }
}

/// The scope of a write transaction ([`crate::CommunityTx`]).
///
/// A write transaction writes inside one community, so this type has no
/// [`Scope::Fleet`] variant. It has no [`Scope::Channels`] variant either: a
/// list of channels is a read fan-out, not one write.
/// [`WriteScope::Community`] is for a write that touches more than one
/// channel, such as a cleanup.
///
/// These do not compile:
///
/// ```compile_fail
/// let _ = buzz_db::WriteScope::Fleet;
/// ```
///
/// ```compile_fail
/// let community = buzz_core::CommunityId::from_uuid(uuid::Uuid::nil());
/// let _ = buzz_db::WriteScope::Channels(community, vec![]);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WriteScope {
    /// One channel in a community.
    Channel(CommunityId, Uuid),
    /// One user's rows in a community.
    User(CommunityId, PublicKey),
    /// The community's home: rows with no channel.
    Home(CommunityId),
    /// Rows in more than one channel of a community.
    Community(CommunityId),
}

impl WriteScope {
    /// The community this write is inside.
    pub fn community(&self) -> CommunityId {
        match self {
            Self::Channel(community, _)
            | Self::User(community, _)
            | Self::Home(community)
            | Self::Community(community) => *community,
        }
    }
}

impl From<WriteScope> for Scope {
    fn from(scope: WriteScope) -> Self {
        match scope {
            WriteScope::Channel(community, channel) => Self::Channel(community, channel),
            WriteScope::User(community, pubkey) => Self::User(community, pubkey),
            WriteScope::Home(community) => Self::Home(community),
            WriteScope::Community(community) => Self::Community(community),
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
            Scope::Community(community),
        ] {
            assert_eq!(scope.community(), Some(community), "{scope:?}");
        }
        assert_eq!(Scope::Fleet.community(), None);
    }

    #[test]
    fn write_scope_converts_to_the_same_scope() {
        let community = CommunityId::from_uuid(Uuid::new_v4());
        let channel = Uuid::new_v4();
        let pubkey = nostr::Keys::generate().public_key();
        for (write, scope) in [
            (
                WriteScope::Channel(community, channel),
                Scope::Channel(community, channel),
            ),
            (
                WriteScope::User(community, pubkey),
                Scope::User(community, pubkey),
            ),
            (WriteScope::Home(community), Scope::Home(community)),
            (
                WriteScope::Community(community),
                Scope::Community(community),
            ),
        ] {
            assert_eq!(write.community(), community, "{write:?}");
            assert_eq!(Scope::from(write), scope);
        }
    }

    #[test]
    fn home_channel_id_is_the_all_zero_uuid() {
        assert_eq!(HOME_CHANNEL_ID.as_bytes(), &[0u8; 16]);
    }
}
